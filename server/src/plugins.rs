use anyhow::{bail, ensure, Context, Result};
use reqwest::{redirect::Policy, Client, StatusCode, Url};
use rfrp_config::logging::Log;
use serde::Deserialize;
use serde_json::{json, Value};
use portable_atomic::AtomicU64;
use std::{sync::{Arc, atomic::Ordering}, time::Duration};
use tokio::{sync::Semaphore, time::timeout};
mod stats;
use stats::{Failure, Outcome, Stats};

const VERSION: &str = "0.1.0";
const DEADLINE: Duration = Duration::from_secs(5);
const MAX_RESPONSE: usize = 256 * 1024;
const MAX_CONCURRENT: usize = 64;
const MAX_PENDING_CLOSE: usize = 1024;
pub(crate) const OPERATIONS: [&str; 6] = ["Login", "NewProxy", "CloseProxy", "Ping", "NewWorkConn", "NewUserConn"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Options {
    name: String,
    addr: String,
    #[serde(default)]
    path: String,
    ops: Vec<String>,
    #[serde(default)]
    tls_verify: bool,
}

struct Hook {
    name: String,
    endpoint: Url,
    client: Client,
    ops: Vec<(&'static str, Stats)>,
    capacity: Semaphore,
    close_capacity: Semaphore,
}

struct Backlog {
    slots: Arc<Semaphore>,
    dropped: AtomicU64,
}

impl Default for Backlog {
    fn default() -> Self {
        Self { slots: Arc::new(Semaphore::new(MAX_PENDING_CLOSE)), dropped: AtomicU64::new(0) }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(try_from = "Vec<Options>")]
pub struct Plugins(Arc<[Hook]>, Arc<Backlog>);

impl TryFrom<Vec<Options>> for Plugins {
    type Error = anyhow::Error;

    fn try_from(options: Vec<Options>) -> Result<Self> {
        let mut hooks = Vec::new();
        for opt in options {
            ensure!(!opt.name.trim().is_empty(), "httpPlugins name is required");
            ensure!(
                !opt.ops.is_empty() && opt.ops.iter().all(|op| OPERATIONS.contains(&op.as_str())),
                "httpPlugins requires a nonempty list of supported operations"
            );
            ensure!(
                opt.path.is_empty() || opt.path.starts_with('/'),
                "httpPlugins path must start with /"
            );
            let addr = if opt.addr.contains("://") {
                opt.addr
            } else {
                format!("http://{}", opt.addr)
            };
            let endpoint = Url::parse(&format!("{addr}{}", opt.path))
                .context("invalid httpPlugins address")?;
            ensure!(
                matches!(endpoint.scheme(), "http" | "https")
                    && endpoint.host().is_some()
                    && endpoint.username().is_empty()
                    && endpoint.password().is_none()
                    && endpoint.fragment().is_none()
                    && endpoint.query().is_none(),
                "invalid httpPlugins URL"
            );
            // Login includes a credential. Keep it on the configured endpoint.
            let client = Client::builder()
                .no_proxy()
                .redirect(Policy::none())
                .danger_accept_invalid_certs(!opt.tls_verify)
                .pool_max_idle_per_host(8)
                .build()?;
            let close_limit = if opt.ops.iter().all(|op| op == "CloseProxy") {
                MAX_CONCURRENT
            } else {
                MAX_CONCURRENT / 2
            };
            hooks.push(Hook {
                name: opt.name,
                endpoint,
                client,
                ops: OPERATIONS.into_iter().filter(|op| opt.ops.iter().any(|s| s == op))
                    .map(|op| (op, Stats::default())).collect(),
                capacity: Semaphore::new(MAX_CONCURRENT),
                close_capacity: Semaphore::new(close_limit),
            });
        }
        Ok(Self(hooks.into(), Arc::default()))
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Decision {
    reject: bool,
    reject_reason: String,
    unchange: bool,
    content: Value,
}

// Only the explicit detailedErrorsToClient response path may disclose the
// upstream refusal. Ordinary log formatting must never render its contents.
pub(crate) struct Refusal(pub(crate) String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("rejected by HTTP plugin")
    }
}

impl std::fmt::Debug for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for Refusal {}

impl Hook {
    async fn send(&self, op: &str, content: &Value, id: &str) -> Result<Decision, Failure> {
        // Queue closures before taking shared capacity so a disconnect storm
        // cannot consume every slot needed by login and other admission checks.
        let (_close_slot, _slot) = if op == "CloseProxy" {
            let close = self
                .close_capacity
                .acquire()
                .await
                .map_err(|_| Failure::Closed)?;
            (
                Some(close),
                self.capacity.acquire().await.map_err(|_| Failure::Closed)?,
            )
        } else {
            (None, self.capacity.try_acquire().map_err(|_| Failure::Busy)?)
        };
        let body = serde_json::to_vec(&json!({"version":VERSION,"op":op,"content":content}))
            .map_err(|_| Failure::Encode)?;
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .query(&[("op", op), ("version", VERSION)])
            .header("X-Frp-Reqid", id)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| Failure::Connect)?;
        if response.status() != StatusCode::OK { return Err(Failure::Http(response.status().as_u16())); }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Failure::Read)?
        {
            if chunk.len() > MAX_RESPONSE - body.len() { return Err(Failure::Oversized); }
            body.extend_from_slice(&chunk);
        }
        // Parsing a nested replacement into Value directly would silently
        // keep only the last copy of a repeated identity or route field.
        let response = rfrp_json::parse(&body).map_err(|_| Failure::InvalidJson)?;
        if !response.is_object() { return Err(Failure::InvalidJson); }
        let decision: Decision = serde_json::from_value(response)
            .map_err(|_| Failure::InvalidJson)?;
        if op != "CloseProxy" && !decision.reject && !decision.unchange && !decision.content.is_object() {
            return Err(Failure::MissingContent);
        }
        Ok(decision)
    }
}

impl Plugins {
    // Each row identifies one configured subscription, even if two plugin
    // names are identical. Numeric cursors remain stable until restart.
    pub(crate) fn snapshot(&self, name: Option<&str>, operation: Option<&str>, after: u64) -> Value {
        let mut items = Vec::new();
        let mut next_after = None;
        'page: for (index, hook) in self.0.iter().enumerate() {
            if name.is_some_and(|n| n != hook.name) { continue; }
            for (offset, (op, stats)) in hook.ops.iter().enumerate() {
                let id = (index * OPERATIONS.len() + offset + 1) as u64;
                if id <= after || operation.is_some_and(|filter| filter != *op) { continue; }
                if items.len() == 100 {
                    next_after = items.last().and_then(|row: &Value| row["id"].as_u64());
                    break 'page;
                }
                let mut row = json!(stats.snapshot());
                row["id"] = id.into();
                row["index"] = (index + 1).into();
                row["name"] = hook.name.chars().take(256).collect::<String>().into();
                row["op"] = (*op).into();
                items.push(row);
            }
        }
        json!({
            "items": items, "next_after": next_after,
            "deadline_ms": DEADLINE.as_millis() as u64, "max_concurrent": MAX_CONCURRENT,
            "pending_close": MAX_PENDING_CLOSE - self.1.slots.available_permits(),
            "max_pending_close": MAX_PENDING_CLOSE,
            "dropped_close": self.1.dropped.load(Ordering::Relaxed),
        })
    }

    #[cfg(any(feature = "standalone", test))]
    pub(crate) fn metrics(&self, out: &mut String) {
        use std::fmt::Write;
        if self.0.is_empty() { return; }
        // Only fixed labels. Neither endpoint names nor request details
        // belong on the scrape listener.
        let mut values = [[0u64; 7]; OPERATIONS.len()];
        for hook in self.0.iter() {
            for (op, stats) in &hook.ops {
                let counts = stats.snapshot();
                let row = &mut values[OPERATIONS.iter().position(|name| name == op).unwrap()];
                let sample = [counts.active, counts.ok, counts.rejected, counts.failed,
                              counts.timed_out, counts.busy, counts.cancelled];
                for (total, n) in row.iter_mut().zip(sample) { *total = total.saturating_add(n); }
            }
        }
        writeln!(out, "# HELP rfrp_plugin_active Pending HTTP callbacks including capacity waits.\n# TYPE rfrp_plugin_active gauge").unwrap();
        for (op, row) in OPERATIONS.iter().zip(&values) {
            writeln!(out, "rfrp_plugin_active{{op=\"{op}\"}} {}", row[0]).unwrap();
        }
        writeln!(out, "# HELP rfrp_plugin_calls_total Settled HTTP plugin callbacks by outcome.\n# TYPE rfrp_plugin_calls_total counter").unwrap();
        for (op, row) in OPERATIONS.iter().zip(&values) {
            let labels = ["ok", "rejected", "failed", "timeout", "busy", "cancelled"];
            for (result, value) in labels.into_iter().zip(&row[1..]) {
                writeln!(out, "rfrp_plugin_calls_total{{op=\"{op}\",result=\"{result}\"}} {value}").unwrap();
            }
        }
        writeln!(out, "# HELP rfrp_plugin_pending_close Pending CloseProxy notifications.\n# TYPE rfrp_plugin_pending_close gauge\nrfrp_plugin_pending_close {}",
                 MAX_PENDING_CLOSE - self.1.slots.available_permits()).unwrap();
        writeln!(out, "# HELP rfrp_plugin_dropped_close_total CloseProxy notifications discarded at capacity.\n# TYPE rfrp_plugin_dropped_close_total counter\nrfrp_plugin_dropped_close_total {}",
                 self.1.dropped.load(Ordering::Relaxed)).unwrap();
    }

    pub fn session(
        &self,
        user: &str,
        run: &str,
        metas: &Value,
        log: &Log,
    ) -> Option<Arc<SessionHooks>> {
        self.0
            .iter()
            .any(|h| h.ops.iter().any(|(op, _)| *op != "Login"))
            .then(|| {
                Arc::new(SessionHooks {
                    plugins: self.clone(),
                    identity: json!({"user":user, "run_id":run, "metas":metas}),
                    log: log.clone(),
                })
            })
    }

    pub fn handles(&self, op: &str) -> bool {
        self.0.iter().any(|hook| hook.ops.iter().any(|(s, _)| *s == op))
    }

    pub async fn apply(
        &self,
        op: &str,
        mut content: Value,
        log: &rfrp_config::logging::Log,
    ) -> Result<Value> {
        let id = format!("{:016x}", rand::random::<u64>());
        let deadline = tokio::time::Instant::now() + DEADLINE;
        for hook in self.0.iter() {
            let Some((_, stats)) = hook.ops.iter().find(|(s, _)| *s == op) else { continue };
            let call = stats.start();
            let result = timeout(
                if op == "CloseProxy" {
                    DEADLINE
                } else {
                    deadline.saturating_duration_since(tokio::time::Instant::now())
                },
                hook.send(op, &content, &id),
            )
            .await
            .unwrap_or(Err(Failure::Timeout));
            let decision = match result {
                Ok(value) => value,
                Err(failure) => {
                    call.finish(Outcome::Error(failure));
                    log.warn(format_args!("plugin {:?} op={op} reqid={id}: plugin {} ({failure:?})",
                                          hook.name, failure.code()));
                    if op == "CloseProxy" { continue; }
                    bail!("send {op} request to plugin error");
                }
            };
            // Closing a proxy is final. Each subscriber receives the original event.
            if op == "CloseProxy" {
                call.finish(Outcome::Ok { modified: false });
                continue;
            }
            if decision.reject {
                call.finish(Outcome::Rejected);
                ensure!(
                    !decision.reject_reason.is_empty() && decision.reject_reason.len() <= 4096,
                    "plugin rejected {op}"
                );
                return Err(Refusal(decision.reject_reason).into());
            }
            if !decision.unchange {
                let mut updated = decision.content;
                // Login is intentionally mutable before authentication. All
                // later hooks operate on the already admitted session.
                if op != "Login" {
                    if let Err(error) = bind_session(op, &content, &mut updated) {
                        call.finish(Outcome::Error(Failure::InvalidChange));
                        return Err(error);
                    }
                }
                content = updated;
            }
            call.finish(Outcome::Ok { modified: !decision.unchange });
        }
        Ok(content)
    }
}

// Keep the authenticated owner stable between callbacks, including when a
// plugin returns only a replacement operation body. Per-operation metadata
// changes are still visible to subsequent plugins in the same chain.
fn bind_session(op: &str, previous: &Value, updated: &mut Value) -> Result<()> {
    let owner = &previous["user"];
    let fields = updated.as_object_mut().context("invalid plugin content")?;
    let next = fields.entry("user").or_insert_with(|| owner.clone());
    let identity = next.as_object_mut().context("invalid plugin session identity")?;
    for field in ["user", "run_id"] {
        let expected = owner[field].as_str().context("missing session identity")?;
        let actual = identity.entry(field).or_insert_with(|| expected.into());
        ensure!(actual.as_str() == Some(expected), "plugin changed session identity");
    }
    identity.entry("metas").or_insert_with(|| owner["metas"].clone());
    if op == "NewProxy" {
        // NewProxyResp and StartWorkConn identify the client's local route
        // by its original name. A different name cannot be correlated or
        // withdrawn safely. Check every hop before the next plugin runs.
        ensure!(previous["proxy_name"].as_str().is_some()
            && fields.get("proxy_name") == Some(&previous["proxy_name"]),
            "plugin changed proxy name");
        let kind = |field: Option<&Value>| -> Result<crate::admin::ProxyType> {
            match field {
                None | Some(Value::Null) => Ok(crate::admin::ProxyType::Tcp),
                Some(Value::String(name)) if name.is_empty() => Ok(crate::admin::ProxyType::Tcp),
                Some(Value::String(name)) => crate::admin::ProxyType::parse(name),
                _ => bail!("invalid plugin proxy type"),
            }
        };
        ensure!(kind(previous.get("proxy_type"))? == kind(fields.get("proxy_type"))?, "plugin changed proxy type");
    }
    if op == "NewWorkConn" {
        let run = owner["run_id"].as_str().context("missing session run ID")?;
        let actual = fields.entry("run_id").or_insert_with(|| run.into());
        ensure!(actual.as_str() == Some(run), "plugin changed work session identity");
    }
    Ok(())
}

pub struct SessionHooks {
    plugins: Plugins,
    identity: Value,
    log: Log,
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    #[test]
    fn map_changes_preserve_the_original_proxy_identity() {
        let request = json!({"user":{"user":"team","run_id":"edge","metas":{"region":"local"}},"proxy_name":"team.test",
            "proxy_type":"http","custom_domains":["test.example"]});
        let mut updated = json!({"proxy_name":"team.test","proxy_type":"http","custom_domains":["other.example"]});
        bind_session("NewProxy", &request, &mut updated).unwrap();
        assert_eq!(updated["user"], request["user"]);
        assert_eq!(updated["custom_domains"][0], "other.example");
        for (field, value) in [("proxy_name", json!("other")), ("proxy_name", Value::Null),
                               ("proxy_type", json!("tcp")), ("proxy_type", Value::Null)] {
            let mut bad = updated.clone();
            bad[field] = value;
            assert!(bind_session("NewProxy", &request, &mut bad).is_err());
        }
        let legacy = json!({"user":request["user"], "proxy_name":"team.test"});
        let mut explicit = json!({"proxy_name":"team.test","proxy_type":"tcp","remote_port":6000});
        bind_session("NewProxy", &legacy, &mut explicit).unwrap();
        let mut missing = json!({"remote_port":6001});
        assert!(bind_session("NewProxy", &legacy, &mut missing).is_err());
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    fn configuration() -> Plugins {
        serde_json::from_value(json!([{
            "name": "test", "addr": "127.0.0.1:1", "ops": ["Login", "Login", "CloseProxy"]
        }])).unwrap()
    }

    #[tokio::test]
    async fn capacity_rejection_and_abandoned_wait_count_once() {
        let hooks = configuration();
        let log = Log::default();
        let full = hooks.0[0].capacity.try_acquire_many(MAX_CONCURRENT as u32).unwrap();
        assert!(hooks.apply("Login", json!({}), &log).await.is_err());
        {
            let mut future = Box::pin(hooks.apply("CloseProxy", json!({}), &log));
            assert!(futures::poll!(&mut future).is_pending());
            let page = hooks.snapshot(None, None, 0);
            assert_eq!(page["items"].as_array().unwrap().len(), 2);
            assert_eq!(page["items"][0]["busy"], 1);
            assert_eq!(page["items"][0]["cancelled"], 0);
            assert_eq!(page["items"][1]["active"], 1);
        }
        drop(full);
        let page = hooks.snapshot(None, Some("CloseProxy"), 0);
        assert_eq!(page["items"][0]["active"], 0);
        assert_eq!(page["items"][0]["cancelled"], 1);
        assert_eq!(hooks.0[0].close_capacity.available_permits(), MAX_CONCURRENT / 2);
        assert_eq!(hooks.0[0].capacity.available_permits(), MAX_CONCURRENT);
    }

    #[tokio::test]
    async fn distinct_gateways_do_not_share_close_budget_or_drop_counters() {
        let first = configuration();
        let second = configuration();
        let session = first.session("owner", "run", &Value::Null, &Log::default()).unwrap();
        let _full = first.1.slots.try_acquire_many(MAX_PENDING_CLOSE as u32).unwrap();
        drop(session.on_close("closed"));
        let a = first.snapshot(None, None, 0);
        let b = second.snapshot(None, None, 0);
        assert_eq!(a["pending_close"], MAX_PENDING_CLOSE);
        assert_eq!(a["dropped_close"], 1);
        assert_eq!(b["pending_close"], 0);
        assert_eq!(b["dropped_close"], 0);
    }

    #[tokio::test]
    async fn duplicate_names_and_filtered_cursors_keep_subscription_identity() {
        let plugins: Plugins = serde_json::from_value(json!(vec![json!({
            "name": "same", "addr": "127.0.0.1:1", "ops": ["Ping", "NewProxy"]
        }); 101])).unwrap();
        let first = plugins.snapshot(Some("same"), Some("Ping"), 0);
        let rows = first["items"].as_array().unwrap();
        assert_eq!(rows.len(), 100);
        let cursor = first["next_after"].as_u64().unwrap();
        assert_eq!(rows.last().unwrap()["id"], cursor);
        let second = plugins.snapshot(Some("same"), Some("Ping"), cursor);
        assert_eq!(second["items"].as_array().unwrap().len(), 1);
        assert_eq!(second["items"][0]["index"], 101);
        assert_eq!(second["items"][0]["op"], "Ping");
        assert!(second["next_after"].is_null());
        assert!(plugins.snapshot(Some("other"), None, 0)["items"].as_array().unwrap().is_empty());
    }
}

impl SessionHooks {
    pub fn handles(&self, op: &str) -> bool {
        self.plugins.handles(op)
    }

    pub async fn apply(&self, op: &str, mut msg: Value) -> Result<Value> {
        msg.as_object_mut()
            .context("invalid plugin message")?
            .insert("user".into(), self.identity.clone());
        self.plugins.apply(op, msg, &self.log).await
    }

    pub fn on_close(self: &Arc<Self>, name: &str) -> Option<CloseNotification> {
        self.handles("CloseProxy")
            .then(|| CloseNotification(self.clone(), name.to_owned()))
    }
}

pub struct CloseNotification(Arc<SessionHooks>, String);

impl Drop for CloseNotification {
    fn drop(&mut self) {
        let pending = &self.0.plugins.1;
        let Ok(permit) = pending.slots.clone().try_acquire_owned() else {
            pending.dropped.fetch_add(1, Ordering::Relaxed);
            self.0
                .log
                .warn(format_args!("CloseProxy notification backlog full"));
            return;
        };
        let hooks = self.0.clone();
        let name = std::mem::take(&mut self.1);
        tokio::spawn(async move {
            let _permit = permit;
            let _ = hooks.apply("CloseProxy", json!({"proxy_name":name})).await;
        });
    }
}

//! Local client management. The canonical configuration path selects
//! an instance. Only its digest is used in the same-user IPC address.
use anyhow::{ensure, Context, Result};
use rfrp_native::config::ClientConfig;
use rfrp_management::Status;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(any(unix, windows))]
use rfrp_native::local;
#[cfg(any(unix, windows))]
use tokio_util::sync::{CancellationToken, DropGuard};

#[cfg(any(unix, windows))]
const QUERY: &[u8] = br#"{"command":"agent_status","schema_version":1}"#;
#[cfg(any(unix, windows))]
const HEALTH: &[u8] = br#"{"command":"agent_health","schema_version":1}"#;
#[cfg(any(unix, windows))]
const LIMIT: usize = 1024 * 1024;

#[cfg(any(unix, windows))]
pub(crate) fn address(file: &Path) -> Result<PathBuf> {
    instance_address(file, "rfrpc")
}

#[cfg(any(unix, windows))]
pub(crate) fn instance_address(file: &Path, prefix: &str) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let path = if file.try_exists()? { file.canonicalize()? } else {
        let parent = file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        parent.canonicalize()?.join(file.file_name().context("missing configuration filename")?)
    };
    let key = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let name = format!("{prefix}-{:x}", key);
    #[cfg(unix)]
    return Ok(local::runtime_dir().join(format!("{}.sock", &name[..prefix.len() + 33])));
    #[cfg(windows)]
    return Ok(PathBuf::from(format!(r"\\.\pipe\{name}")));
}

#[cfg(any(unix, windows))]
pub(crate) async fn serve(listener: local::Listener, request_limit: usize, response_limit: usize,
                          respond: impl Fn(&[u8]) -> Result<Vec<u8>> + Clone + Send + Sync + 'static) -> Result<()> {
    serve_async(listener, request_limit, response_limit, move |bytes| {
        std::future::ready(respond(&bytes).map(Reply::data))
    }).await
}

// Keep the process alive until the final reply has been flushed, including
// the named-pipe read barrier. A lost CLI never cancels an accepted stop.
#[cfg(any(unix, windows))]
struct Reply {
    data: Vec<u8>,
    _exit: Option<DropGuard>,
}

#[cfg(any(unix, windows))]
impl Reply {
    fn data(data: Vec<u8>) -> Self { Self { data, _exit: None } }
}

#[cfg(any(unix, windows))]
async fn serve_async<F>(mut listener: local::Listener, request_limit: usize, response_limit: usize,
    respond: impl Fn(Vec<u8>) -> F + Clone + Send + Sync + 'static) -> Result<()>
where F: std::future::Future<Output = Result<Reply>> + Send + 'static {
    let mut requests = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(done) = requests.join_next(), if !requests.is_empty() => {
                if let Err(error) = done { eprintln!("client status task ended: {error}"); }
            }
            result = listener.accept(), if requests.len() < 8 => {
                let mut stream = result?;
                let respond = respond.clone();
                requests.spawn(async move {
                    let limit = Duration::from_secs(3);
                    let Ok(Ok(request)) = tokio::time::timeout(limit, local::receive(&mut stream, request_limit)).await else { return };
                    let Ok(response) = respond(request).await else { return };
                    let _ = tokio::time::timeout(limit, async {
                        ensure!(response.data.len() <= response_limit, "client status response too large");
                        local::send(&mut stream, &response.data).await?;
                        #[cfg(windows)]
                        {
                            use tokio::io::AsyncReadExt;
                            let _ = stream.read(&mut [0]).await;
                        }
                        Ok::<_, anyhow::Error>(())
                    }).await;
                });
            }
        }
    }
}

#[cfg(any(unix, windows))]
pub(crate) async fn run_ready(file: &Path, config: ClientConfig, ready: Option<rfrp_native::session::Ready>,
                              signal: CancellationToken) -> Result<()> {
    if let Some(store) = &config.store_file {
        let path = file.parent().unwrap_or(Path::new(".")).join(store);
        tokio::task::spawn_blocking(move || super::check_store_write(&path, crate::persistence::StoreMode::Native))
            .await.context("Store startup check stopped")?;
    }
    #[cfg(unix)]
    if let Some(auth) = &config.auth {
        auth.warn_permissions(file);
    }
    let listener = if config.local_status {
        Some(local::Listener::bind(&address(file)?).await.context("bind native client management")?)
    } else { None };
    if signal.is_cancelled() { return Ok(()); }
    let (status, reload, connect) = rfrp_native::session::connect_with_ready(config, file.to_owned(), ready)?;
    let exit = CancellationToken::new();
    let ipc = async {
        let Some(listener) = listener else { return std::future::pending().await };
        let limit = if reload.is_some() { 16 * 1024 } else { 128 };
        let manager = std::sync::Arc::new(Manager {
            status: status.clone(), reload, exit: exit.clone(), stopping: tokio::sync::Mutex::new(()),
        });
        serve_async(listener, limit, LIMIT, move |request| {
            let manager = manager.clone();
            async move { manager.reply(request).await }
        }).await
    };
    tokio::select! {
        result = connect => result,
        result = ipc => result,
        _ = exit.cancelled() => Ok(()),
        _ = async { signal.cancelled().await; let _ = drain(&status).await; } => Ok(()),
    }
}

async fn drain(status: &rfrp_native::session::AgentStatus) -> Result<()> {
    status.drain().await?;
    status.drained().await
}

#[cfg(any(unix, windows))]
struct Manager {
    status: rfrp_native::session::AgentStatus,
    reload: Option<rfrp_native::session::TargetReloader>,
    exit: CancellationToken,
    stopping: tokio::sync::Mutex<()>,
}

#[cfg(any(unix, windows))]
impl Manager {
    async fn reply(&self, request: Vec<u8>) -> Result<Reply> {
        let limit = Duration::from_secs(3);
        if request == QUERY {
            return Ok(Reply::data(serde_json::to_vec(&self.status.snapshot())?));
        }
        if request == HEALTH {
            let report = tokio::time::timeout(limit, self.status.health()).await?;
            return Ok(Reply::data(serde_json::to_vec(&report)?));
        }
        let cmd: Action = serde_json::from_slice(&request)?;
        if let Action::Stop { schema_version: 1, grace_ms } = cmd {
            return Ok(self.stop(grace_ms).await);
        }
        let result = tokio::time::timeout(limit, async {
            if let Action::Drain { schema_version: 1 } = cmd {
                self.status.drain().await?;
                return Ok(lifecycle_reply("draining"));
            }
            let handler = self.reload.clone().context("local_reload is disabled. Enable it at startup")?;
            Ok::<_, anyhow::Error>(serde_json::to_vec(&cmd.run(handler).await?)?)
        }).await.context("management request timed out. Check rfrpc info before retrying").and_then(|r| r);
        Ok(Reply::data(result.unwrap_or_else(|e| serde_json::json!({"error":e.to_string()}).to_string().into_bytes())))
    }

    async fn stop(&self, grace_ms: u32) -> Reply {
        let outcome = if grace_ms == 0 {
            "stopped"
        } else {
            // Reserve only one waiting IPC slot. An immediate stop can
            // still override a long deadline, even if its caller went away.
            let Ok(_owner) = self.stopping.try_lock() else {
                return Reply::data(br#"{"error":"stop already pending. Use stop without --grace to exit now"}"#.to_vec());
            };
            match tokio::time::timeout(Duration::from_millis(grace_ms.into()), drain(&self.status)).await {
                Ok(Ok(())) => "drained",
                Ok(Err(_)) => "disconnected",
                Err(_) => "timed_out",
            }
        };
        Reply { data: lifecycle_reply(outcome), _exit: Some(self.exit.clone().drop_guard()) }
    }
}

#[cfg(any(unix, windows))]
fn lifecycle_reply(outcome: &str) -> Vec<u8> {
    serde_json::json!({"schema_version":1, "mode":"native", "outcome":outcome}).to_string().into_bytes()
}

#[cfg(any(unix, windows))]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Drain { schema_version: u8 },
    Stop { schema_version: u8, grace_ms: u32 },
    PreviewTargets { schema_version: u8 },
    ReloadTargets { schema_version: u8 },
    ApplyTargets { schema_version: u8, preview_id: String },
    ReadStore { schema_version: u8 },
    EditStore { schema_version: u8, edit: rfrp_native::config::StoreEdit, expected: Option<u64>, dry_run: bool },
}

#[cfg(any(unix, windows))]
impl Action {
    async fn run(self, handler: rfrp_native::session::TargetReloader) -> Result<Value> {
        match self {
            Self::PreviewTargets { schema_version:1 } => handler.reload(true,None).await,
            Self::ReloadTargets { schema_version:1 } => handler.reload(false,None).await,
            Self::ApplyTargets { schema_version:1, preview_id } => handler.reload(false,Some(preview_id)).await,
            Self::ReadStore { schema_version:1 } => handler.store(),
            Self::EditStore { schema_version:1, edit, expected, dry_run } => handler.edit_store(edit,expected,dry_run).await,
            _ => anyhow::bail!("unknown agent request version"),
        }
    }
}

#[cfg(any(unix, windows))]
pub(crate) async fn lifecycle(path: &Path, timeout: Duration, grace_ms: Option<u32>, json: bool) -> Result<()> {
    let action = match grace_ms {
        Some(grace_ms) => Action::Stop { schema_version: 1, grace_ms },
        None => Action::Drain { schema_version: 1 },
    };
    let body = request(path, timeout, action).await?;
    let outcome = body["outcome"].as_str().context("missing client shutdown result")?;
    ensure!(body["mode"] == "native" && body["schema_version"] == 1 && match grace_ms {
        None => outcome == "draining",
        Some(0) => outcome == "stopped",
        Some(_) => matches!(outcome, "drained" | "timed_out" | "disconnected"),
    }, "invalid client shutdown result");
    if json { println!("{body}"); }
    else if grace_ms.is_none() { println!("New connections disabled. Check 'rfrpc info' and use 'rfrpc stop' to exit."); }
    else if outcome == "timed_out" { println!("Stopped (timed_out). The grace period expired. Remaining connections were closed."); }
    else if outcome == "disconnected" { println!("Stopped (disconnected). Gateway disconnected before drain completion was confirmed."); }
    else { println!("stop success ({outcome})"); }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn lifecycle(_: &Path, _: Duration, _: Option<u32>, _: bool) -> Result<()> {
    anyhow::bail!("local client management requires Unix or Windows")
}

#[cfg(any(unix, windows))]
pub(crate) async fn store(path: &Path, timeout: Duration, edit: Option<rfrp_native::config::StoreEdit>,
                          expected: Option<u64>, dry_run: bool) -> Result<Value> {
    let action = match edit {
        Some(edit) => Action::EditStore {schema_version:1, edit, expected, dry_run},
        None => Action::ReadStore {schema_version:1},
    };
    let body = request(path, timeout, action).await?;
    ensure!(body["mode"]=="native" && body["schema_version"]==1 && body["revision"].is_u64(),
        "invalid Store reply. Inspect 'rfrpc store ls' before retrying");
    Ok(body)
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn store(_: &Path, _: Duration, _: Option<rfrp_native::config::StoreEdit>, _: Option<u64>, _: bool) -> Result<Value> {
    anyhow::bail!("local client management requires Unix or Windows")
}

#[cfg(any(unix, windows))]
pub(crate) async fn reload(path: &Path, timeout: Duration, dry_run: bool,
                           expected: Option<&str>, json: bool) -> Result<()> {
    ensure!(!timeout.is_zero(), "client management request timed out before sending");
    let action = match (dry_run, expected) {
        (true, None) => Action::PreviewTargets { schema_version: 1 },
        (false, None) => Action::ReloadTargets { schema_version: 1 },
        (false, Some(value)) => {
            ensure!(value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()), "invalid preview ID");
            Action::ApplyTargets { schema_version: 1, preview_id: value.into() }
        }
        (true, Some(_)) => anyhow::bail!("--dry-run and --if-preview cannot be combined"),
    };
    let body=request(path,timeout,action).await?;
    print_reload(body,dry_run,json)
}

#[cfg(any(unix, windows))]
async fn request(path:&Path, timeout:Duration, action:Action) -> Result<Value> {
    ensure!(!timeout.is_zero(), "client management request timed out before sending");
    let payload = serde_json::to_vec(&action)?;
    ensure!(payload.len()<=16*1024, "request exceeds 16 KiB");
    let body: Value = tokio::time::timeout(timeout, async {
        let mut socket = local::connect(path).await.context("native client unavailable")?;
        local::send(&mut socket, &payload).await?;
        let bytes = local::receive(&mut socket, LIMIT).await.context("no management reply. Check 'rfrpc info' before retrying")?;
        Ok::<_,anyhow::Error>(serde_json::from_slice(&bytes)?)
    }).await.context("management request timed out. Check 'rfrpc info' before retrying")??;
    if let Some(message) = body["error"].as_str() {
        if message == "invalid configuration or unsupported service change" {
            anyhow::bail!("{message}. Run rfrpc verify -c FILE with the same environment to locate configuration errors. Restart for settings outside the enabled reload scope");
        }
        anyhow::bail!("{}", message.escape_debug());
    }
    Ok(body)
}

#[cfg(any(unix, windows))]
fn print_reload(body: Value, dry_run: bool, json: bool) -> Result<()> {
    ensure!(body["schema_version"] == 1 && body["mode"] == "native" && body["dry_run"] == dry_run
        && body["revision"].is_u64() && (!dry_run || body["preview_id"].is_string()),
        "invalid target reload response");
    let changes = body["changed"].as_array().context("missing target changes")?;
    if json {
        println!("{body}");
    } else {
        println!("Target revision    {}", body["revision"]);
        let count = |key: &str| body[key].as_array().map_or(0, Vec::len);
        let access = &body["access_changes"];
        let access_count = |key: &str| access[key].as_array().map_or(0, Vec::len);
        println!("{}    {}", if dry_run { "Would change" } else { "Changed" },
            changes.len() + count("added") + count("removed") + access_count("added") + access_count("removed"));
        for name in changes { println!("  {}", text(name)); }
        if access.is_object() {
            if access_count("added") + access_count("removed") == 0 {
                println!("Private access order changed. Existing connections stay open.");
            } else {
                println!("ACCESS\tTYPE\tBIND\tPROVIDER\tSERVICE\tPATH");
                for (key, label) in [("removed", "Remove"), ("added", "Add")] {
                    for row in access[key].as_array().into_iter().flatten() {
                        let values = ["type", "bind", "provider", "service", "path"].map(|field| text(&row[field]));
                        println!("{label}\t{}", values.join("\t"));
                    }
                }
                if access_count("removed") > 0 {
                    println!("Removing or replacing an access listener closes its connections.");
                }
            }
        }
        if let Some(items) = body["per_request"].as_array().filter(|items| !items.is_empty()) {
            println!("New requests on existing connections use the updated target:");
            for name in items { println!("  {}", text(name)); }
        }
        if let Some(items) = body["plugins"].as_array().filter(|rows| !rows.is_empty()) {
            println!("SERVICE\tOLD PLUGIN\tNEW PLUGIN\tCLOSE EXISTING");
            for row in items {
                println!("{}\t{}\t{}\t{}", text(&row["name"]), text(&row["from"]),
                         text(&row["to"]), text(&row["close_existing"]));
            }
        }
        if let Some(change) = body.get("default_compression_change") {
            println!("Default compression    {} -> {}", text(&change["from"]), text(&change["to"]));
            println!("Only services without an explicit compression policy inherit this default.");
        }
        if let Some(change) = body.get("pool_mode_change") {
            println!("Pool mode         {} -> {}", text(&change["from"]), text(&change["to"]));
        }
        if let Some(change) = body.get("pool_count_change") {
            println!("Pool requested    {} -> {}", text(&change["from"]), text(&change["to"]));
            println!("The gateway caps the target. Existing transfers stay open.");
        }
        if let Some(items) = body["multiplex_changes"].as_array().filter(|rows| !rows.is_empty()) {
            println!("SERVICE\tOLD MUX\tNEW MUX\tINHERITED");
            for row in items {
                println!("{}\t{}\t{}\t{}", text(&row["name"]), text(&row["from"]),
                    text(&row["to"]), text(&row["inherited"]));
            }
        }
        if let Some(items) = body["compression_changes"].as_array().filter(|rows| !rows.is_empty()) {
            println!("SERVICE\tOLD COMPRESSION\tNEW COMPRESSION\tINHERITED");
            for row in items {
                println!("{}\t{}\t{}\t{}", text(&row["name"]), text(&row["from"]),
                         text(&row["to"]), text(&row["inherited"]));
            }
            println!("Existing connections keep their codec. Check new connections with 'rfrps conn -j'.");
        }
        if let Some(ports) = body["ports"].as_array().filter(|items| !items.is_empty()) {
            println!("SERVICE\tFROM\tTO");
            let port = |v: &Value| if v == 0 { "auto".to_owned() } else { text(v) };
            for row in ports {
                println!("{}\t{}\t{}", text(&row["name"]), port(&row["from"]), port(&row["to"]));
            }
        }
        if body["gateway_update"] == true {
            if dry_run {
                println!("Gateway update required. Removing or moving a port closes its streams.");
            } else {
                println!("Gateway updated. Check 'rfrpc st' for active and suspended services.");
            }
        }
        if dry_run { println!("Preview ID         {}", text(&body["preview_id"])); }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn reload(_: &Path, _: Duration, _: bool, _: Option<&str>, _: bool) -> Result<()> {
    anyhow::bail!("local client management requires Unix or Windows")
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn run_ready(file: &Path, config: ClientConfig, ready: Option<rfrp_native::session::Ready>,
                              signal: tokio_util::sync::CancellationToken) -> Result<()> {
    let (status, _, connect) = rfrp_native::session::connect_with_ready(config, file.to_owned(), ready)?;
    tokio::select! {
        result = connect => result,
        _ = async { signal.cancelled().await; let _ = drain(&status).await; } => Ok(()),
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn address(_: &Path) -> Result<PathBuf> {
    anyhow::bail!("local client management requires Unix or Windows")
}

#[cfg(any(unix, windows))]
pub(crate) async fn read(path: &Path, timeout: Duration) -> Result<Value> {
    query(path, timeout, QUERY).await
}

#[cfg(any(unix, windows))]
pub(crate) async fn health(path: &Path, timeout: Duration) -> Result<Value> {
    query(path, timeout, HEALTH).await
}

#[cfg(any(unix, windows))]
async fn query(path: &Path, timeout: Duration, request: &[u8]) -> Result<Value> {
    ensure!(
        !timeout.is_zero(),
        "client management request timed out before sending"
    );
    tokio::time::timeout(timeout, async {
        let mut stream = local::connect(path)
            .await
            .context("native client status unavailable")?;
        local::send(&mut stream, request).await?;
        let body = local::receive(&mut stream, LIMIT).await?;
        let report: Value = serde_json::from_slice(&body)?;
        ensure!(
            report["schema_version"] == 1
                && report["mode"] == "native"
                && report["phase"].is_string()
                && report["services"].is_array(),
            "invalid native client status"
        );
        Ok(report)
    })
    .await
    .context("client management request timed out")?
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn read(_: &Path, _: Duration) -> Result<Value> {
    anyhow::bail!("local client management requires Unix or Windows")
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn health(_: &Path, _: Duration) -> Result<Value> {
    anyhow::bail!("local client management requires Unix or Windows")
}

pub(crate) fn groups(report: &mut Value) -> Result<Status> {
    let rows: Vec<rfrp_management::ProxyStatus> = serde_json::from_value(report["services"].take())?;
    let mut groups = Status::new();
    for row in rows {
        groups.entry(row.kind.clone()).or_default().push(row);
    }
    if let Some(access)=report["access"].as_array() {
        for a in access {
            let row: rfrp_management::ProxyStatus = serde_json::from_value(serde_json::json!({
                "type":a["type"],"name":a["service"],"role":"access","provider":a["provider"],
                "local_addr":a["bind"].as_str().or_else(||report["vnet"]["address"].as_str()),"remote_addr":a["peer"].as_str().unwrap_or("private"),"status":a["status"],"plugin":"","err":""
            }))?;
            groups.entry(row.kind.clone()).or_default().push(row);
        }
    }
    if groups.is_empty() { groups.insert("tcp".into(), Vec::new()); }
    Ok(groups)
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.escape_debug().to_string(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    }
}

pub(crate) fn print_health(report: &Value) -> Result<()> {
    println!("NAME\tTYPE\tSTATUS\tHEALTH\tHEALTHY\tUNHEALTHY\tPENDING\tUNCHECKED");
    for row in report["services"].as_array().context("missing native services")? {
        let health = &row["route_health"];
        let columns = ["name", "type", "status"].map(|key| text(&row[key]));
        let checks = ["state", "healthy", "unhealthy", "pending", "unchecked"].map(|key| text(&health[key]));
        println!("{}\t{}", columns.join("\t"), checks.join("\t"));
    }
    if let Some(entries) = report["access"].as_array() {
        for entry in entries {
            println!("{}/{}\t{}\t{}\t-\t-\t-\t-\t-",text(&entry["provider"]),text(&entry["service"]),
                text(&entry["type"]),text(&entry["status"]));
        }
    }
    Ok(())
}

pub(crate) fn print(report: &mut Value, info: bool, json: bool) -> Result<()> {
    if json {
        if info {
            println!("{report}");
        } else {
            println!("{}", serde_json::to_string(&groups(report)?)?);
        }
        return Ok(());
    }
    if matches!(report["phase"].as_str(), Some("draining" | "drained" | "drain_failed")) {
        println!("{:<18} {} ({} streams remaining)", "Drain", text(&report["phase"]), text(&report["drain_streams"]));
        if report["drain_failed"] == true { println!("Gateway disconnected before drain completed."); }
    }
    if let Some(failure) = report.get("last_failure").filter(|v| v.is_object()) {
        println!("{:<18} {}", "Last failure", text(&failure["code"]));
        if let Some(index) = failure["proxy_hop"].as_u64() {
            if report["proxy_source"] == "environment" {
                println!("{:<18} transport.proxy_from_env", "Proxy hop");
            } else {
                println!("{:<18} transport.proxy[{index}]", "Proxy hop");
            }
        }
        if let Some(code) = failure["status"].as_u64() {
            println!("{:<18} {code}", "Proxy reply");
        }
        println!("{:<18} {}", "Hint", text(&failure["hint"]));
    }
    if info {
        for (field, label) in [
            ("gateway", "Gateway"),
            ("phase", "State"),
            ("run_id", "Session"),
            ("attempts", "Attempts"),
            ("last_error", "Last error"),
            ("auth_method", "Authentication"),
            ("encryption", "Encryption"),
            ("transport_protocol", "Transport"),
            ("custom_dns", "Custom DNS"),
            ("proxy_source", "Proxy source"),
            ("proxy_hops", "Proxy hops"),
            ("source_ip", "Source IP"),
            ("dial_timeout_ms", "Dial timeout (ms)"),
            ("multiplexed", "Multiplexed"),
            ("work_mode", "Service transport"),
            ("default_multiplex", "Default multiplex"),
            ("default_compression", "Default compression"),
            ("codec_capacity", "Codec capacity"),
            ("uptime_seconds", "Uptime (s)"),
            ("online_seconds", "Online (s)"),
            ("active", "Active streams"),
            ("local_reload", "Local reload"),
            ("dynamic_services", "Dynamic services"),
            ("pool_mode", "Pool mode"),
            ("pool_requested", "Pool requested"),
            ("pool_target", "Pool target"),
            ("pool_connecting", "Pool connecting"),
            ("pool_reload_ready", "Pool reload"),
            ("pool_limit_revision", "Pool limit version"),
            ("dynamic_plugins", "Dynamic plugins"),
            ("service_reload_ready", "Service reload"),
            ("target_revision", "Target revision"),
        ] {
            println!("{label:<18} {}", text(&report[field]));
        }
        if matches!(report["auth_method"].as_str(), Some("token" | "mtls" | "oidc")) {
            if let Some(name) = report["user"].as_str() {
                println!("{:<18} {name}", "Named account");
            } else {
                println!("{:<18} global access", "Tunnel access");
            }
        }
        if let Some(id) = report["client_id"].as_str() {
            println!("{:<18} {}", "Client ID", id);
        }
        if let Some(revision) = report.get("store_revision") {
            println!("{:<18} {}", "Store revision", revision);
            println!("{:<18} {}", "Store entries", report["store_entries"]);
        }
        if report["auth_method"] == "oidc" {
            println!("{:<18} {}", "JWT expiry (Unix)", text(&report["oidc_expires_at"]));
            println!("{:<18} {}", "OIDC refreshes", text(&report["oidc_refreshes"]));
            println!("{:<18} {}", "Refresh failures", text(&report["oidc_refresh_failures"]));
        }
        if let Some(log) = report.get("logging") {
            println!("Log instance       {}", text(&log["instance_id"]));
            println!("Log format         {} ({})", text(&log["format"]), text(&log["level"]));
            println!("Log queue          {} queued, {} dropped, {} write errors",
                     log["queued"], log["dropped"], log["write_errors"]);
        }
        if let Some(hash) = report["gateway_certificate"].get("sha256") {
            println!("Gateway SHA-256    {}", text(hash));
        }
        if let Some(hash) = report["device_certificate"].get("sha256") {
            println!("Device SHA-256     {}", text(hash));
            println!("Device valid until {} (Unix seconds)", text(&report["device_certificate"]["notAfterUnix"]));
        }
        if matches!(report["auth_method"].as_str(), Some("mutual_tls" | "mtls")) && report["identity_changes"].is_u64() {
            println!("Device changes     {}", text(&report["identity_changes"]));
            println!("Key load failures  {}", text(&report["identity_load_failures"]));
            if report["device_renewals"].is_u64() {
                println!("Auto renew device  {}", text(&report["auto_renew_device"]));
                println!("Device renewals    {}", text(&report["device_renewals"]));
                println!("Renewal failures   {}", text(&report["device_renewal_failures"]));
            }
        }
        for (key, label) in [("sent", "To gateway"), ("received", "From gateway")] {
            let stats = &report["traffic"];
            let ratio = report["savings_percent"][key]
                .as_f64()
                .map_or_else(|| "-".to_owned(), |pct| format!("{pct:.2}%"));
            println!(
                "{label:<18} {} plain bytes, {} framed bytes, savings {ratio}",
                text(&stats[format!("{key}_plain")]),
                text(&stats[format!("{key}_framed")])
            );
        }
    }
    if let Some(net)=report.get("vnet") {
        println!("VIRTUAL NETWORK\tPEERS\tTX(B)\tRX(B)\tDROPPED");
        println!("{}", ["address","online_peers","sent_bytes","received_bytes","dropped_packets"].map(|k|text(&net[k])).join("\t"));
        if let Some(errors)=net["peer_errors"].as_object() {
            for (peer,reason) in errors { println!("Peer {peer}  {}", text(reason)); }
        }
    }
    if let Some(rows)=report["access"].as_array() {
        println!("PRIVATE ACCESS\tSERVICE\tTYPE\tBIND/PEER\tSTATUS\tPOLICY\tLAST PATH\tDIRECT\tLAN\tFALLBACK\tREFUSED\tREASON");
        for row in rows {
            let endpoint = if row["type"]=="vnet" {"peer"} else {"bind"};
            let policy = ["provider","service","type",endpoint,"status","path"].map(|k|text(&row[k]));
            let path = ["last_path","direct","lan","fallback","refused","last_failure"].map(|k|text(&row["routing"][k]));
            println!("{}\t{}", policy.join("\t"), path.join("\t"));
        }
    }
    if report["services"].as_array().is_some_and(|rows|rows.is_empty()) && report["access"].as_array().is_some_and(|rows|!rows.is_empty()) {return Ok(());}
    println!("NAME\tSTATUS\tLOCAL\tPLUGIN\tPORT\tCOMPRESSION\tACTIVE\tFAILED\tERROR\tPOLICY-CLOSED\tTYPE\tLIMIT(B/s)\tMUX\tRESET");
    for row in report["services"]
        .as_array()
        .context("missing native services")?
    {
        let columns = [
            &row["name"],
            &row["status"],
            &row["local_addr"],
            &row["plugin"],
            &row["port"],
            &row["compression"],
            &row["work"]["active"],
            &row["work"]["failed"],
            &row["err"],
            &row["work"]["policy_closed"],
            &row["type"],
            &row["bandwidth_bytes_per_second"],
            &row["multiplex"],
            &row["work"]["reset"],
        ];
        println!("{}", columns.map(text).join("\t"));
    }
    Ok(())
}

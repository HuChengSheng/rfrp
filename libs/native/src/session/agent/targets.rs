//! One writer prepares the candidate outside the async runtime. Once a
//! registration request is sent, the session owns it through confirmation.
use super::{status::{AgentStatus, Targets}, ClientConfig};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

pub(super) struct Update {
    pub targets: Targets,
    pub result: oneshot::Sender<Result<()>>,
    pub _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub struct TargetReloader(Arc<Inner>);

struct Inner {
    config: Arc<ClientConfig>,
    status: AgentStatus,
    file: PathBuf,
    canonical: PathBuf,
    key: [u8; 32],
    writer: Arc<Semaphore>,
}

impl TargetReloader {
    pub(super) fn new(config: Arc<ClientConfig>, status: AgentStatus, file: PathBuf) -> Result<Self> {
        let mut key = [0;32];
        OsRng.fill_bytes(&mut key);
        let canonical = if file.try_exists()? { file.canonicalize()? } else {
            let parent = file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
            parent.canonicalize()?.join(file.file_name().context("missing config filename")?)
        };
        Ok(Self(Arc::new(Inner {
            config, status, file, canonical, key, writer: Arc::new(Semaphore::new(1)),
        })))
    }

    pub async fn reload(&self, dry_run: bool, expected: Option<String>) -> Result<Value> {
        use crate::diagnostics::Fields;
        let result = self.apply(dry_run, expected).await;
        let event = if dry_run { "config_preview" } else { "config_reload" };
        let log = &self.0.config.logger;
        match &result {
            Ok(summary) => log.info(event, Fields {
                revision: summary["revision"].as_u64(),
                code: Some(if dry_run { "validated" } else { "applied" }),
                ..Fields::default()
            }),
            Err(err) => log.warn(event, Fields::code(match err.to_string().as_str() {
                "invalid configuration or unsupported service change" => "invalid_config",
                "target preview no longer matches" => "stale_preview",
                "target reload busy" => "busy",
                "service changes require an online compatible gateway" => "offline",
                _ => "rejected_or_incomplete",
            })),
        }
        result
    }

    async fn apply(&self, dry_run: bool, expected: Option<String>) -> Result<Value> {
        ensure!(!dry_run || expected.is_none(), "preview does not accept a guard");
        let inner = self.0.clone();
        let permit = inner.writer.clone().try_acquire_owned().context("target reload busy")?;
        let old = inner.status.targets();
        let revision = old.revision;
        let previous_default = old.default_compression;
        let previous_pool = old.pool_count;
        let (permit, mut targets, changes, mac, registration, removed, details) = tokio::task::spawn_blocking(move || {
            ensure!(inner.file.canonicalize()? == inner.canonical, "configuration location changed");
            let (default_compression, pool_count, next) = inner.config.target_changes(&inner.file, &inner.canonical, &old.routes)?;
            let mut mac = Hmac::<Sha256>::new_from_slice(&inner.key).expect("valid key");
            mac.update(b"rfrp/native-services/5");
            mac.update(&revision.to_be_bytes());
            mac.update(&(pool_count as u64).to_be_bytes());
            // Protect even a default masked by overrides or an empty list.
            mac.update(&serde_json::to_vec(&default_compression)?);
            let mut changes = Vec::new();
            let mut ports = Vec::new();
            let mut added = Vec::new();
            let mut plugins = Vec::new();
            let mut compression = Vec::new();
            let mut per_request = Vec::new();
            let removed: Vec<_> = old.routes.iter().filter(|a| !next.iter().any(|b| a.name == b.name))
                .map(|a| a.name.clone()).collect();
            let mut registration = old.routes.len() != next.len() || previous_pool != pool_count;
            for (i, service) in next.iter().enumerate() {
                let existing = old.routes.iter().find(|a| a.name == service.name);
                let prior = existing.map(|a| a.port);
                if existing.is_some_and(|a| a.target != service.target && a.port == service.port
                    && a.request_route.as_ref().zip(service.request_route.as_ref())
                        .is_some_and(|(before,after)| Arc::ptr_eq(before,after))) {
                    per_request.push(service.name.clone());
                }
                if inner.config.dynamic_plugins {
                    service.sign_plugin(&mut mac)?;
                    if existing.map_or(service.plugin_name().is_some(), |a| !a.shares_policy(service)) {
                        plugins.push(json!({"name":service.name, "from":existing.and_then(|s| s.plugin_name()),
                                            "to":service.plugin_name(), "close_existing":existing.is_some()}));
                    }
                }
                if prior != Some(service.port) {
                    ensure!(!old.routes.iter().any(|a| a.port == service.port), "port still in use");
                    if prior.is_none() { added.push(service.name.clone()); }
                    ports.push(json!({"name": service.name, "from":prior, "to":service.port}));
                }
                let offer = super::offer(service, default_compression);
                let inherited_change = service.compression.is_none() && previous_default != default_compression;
                if let Some(a) = existing.filter(|a| inherited_change || !a.same_compression(service)) {
                    let old_offer = super::offer(a, previous_default);
                    compression.push(json!({
                        "name":service.name, "from":old_offer.compression, "to":offer.compression,
                        "was_compressible":old_offer.compressible, "compressible":offer.compressible,
                        "inherited":service.compression.is_none(),
                    }));
                }
                let wire = serde_json::to_vec(&offer)?;
                // Distinguish an explicit policy from an equal inherited one.
                mac.update(&[u8::from(service.compression.is_some())]);
                mac.update(&(wire.len() as u64).to_be_bytes());
                mac.update(&wire);
                mac.update(&(service.target.len() as u64).to_be_bytes());
                mac.update(service.target.as_bytes());
                registration |= old.routes.get(i).is_none_or(|a| super::offer(a, previous_default) != offer);
                if existing.is_some_and(|a| inherited_change || !Arc::ptr_eq(a, service)) {
                    changes.push(service.name.clone());
                }
            }
            for a in old.routes.iter().filter(|a| removed.contains(&a.name)) {
                ports.push(json!({"name":a.name, "from":a.port, "to":null}));
            }
            let targets = Targets { revision, default_compression, pool_count, routes: Arc::new(next) };
            Ok::<_, anyhow::Error>((permit, targets, changes, mac, registration, removed,
                                    (added, ports, plugins, per_request, compression)))
        }).await.context("target reload worker stopped")?
            .map_err(|_| anyhow::anyhow!("invalid configuration or unsupported service change"))?;
        let (added, ports, plugins, per_request, compression) = details;
        let default_changed = previous_default != targets.default_compression;
        let mut result = json!({"schema_version":1, "mode":"native", "revision":revision, "added": added,
                                "dry_run":dry_run, "changed":changes, "removed":removed,
                                "gateway_update":registration, "ports":ports, "plugins":plugins,
                                "per_request":per_request, "compression_changes":compression});
        if default_changed {
            result["default_compression_change"] = json!({
                "from":previous_default, "to":targets.default_compression,
            });
        }
        if previous_pool != targets.pool_count {
            result["pool_count_change"] = json!({"from":previous_pool, "to":targets.pool_count});
        }
        if dry_run {
            result["preview_id"] = hex::encode(mac.finalize().into_bytes()).into();
        } else {
            if let Some(expected) = expected {
                let mut bytes = [0;32];
                ensure!(expected.len() == 64 && hex::decode_to_slice(expected, &mut bytes).is_ok()
                    && mac.verify_slice(&bytes).is_ok(), "target preview no longer matches");
            }
            if registration || !changes.is_empty() || default_changed {
                let revision = revision.checked_add(1).context("target revision exhausted")?;
                targets.revision = revision;
                if registration {
                    let updater = self.0.status.updater().context("service changes require an online compatible gateway")?;
                    let (result, ack) = oneshot::channel();
                    updater.try_send(Update { targets, result, _permit: permit })
                        .map_err(|_| anyhow::anyhow!("service update unavailable"))?;
                    ack.await.context("gateway session ended during service update")??;
                } else {
                    self.0.status.publish(targets);
                }
                result["revision"] = revision.into();
            }
        }
        Ok(result)
    }
}

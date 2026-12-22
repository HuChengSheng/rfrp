//! One writer prepares the candidate outside the async runtime. Once a
//! registration request is sent, the session owns it through confirmation.
use super::{
    status::{AgentStatus, Targets},
    ClientConfig,
};
use crate::config::{store::Publication, StoreEdit};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{oneshot, OwnedSemaphorePermit};

pub(super) struct Update {
    pub targets: Targets,
    pub registration: bool,
    pub result: oneshot::Sender<Result<bool>>,
    pub publication: Option<Publication>,
    pub _permit: OwnedSemaphorePermit,
}

impl Update {
    pub(super) async fn publish_store(&mut self) -> Result<bool> {
        match self.publication.take() {
            Some(pending) => pending.commit().await,
            None => Ok(true),
        }
    }
}

#[derive(Clone)]
pub struct TargetReloader(Arc<Inner>);

struct Inner {
    config: Arc<ClientConfig>,
    status: AgentStatus,
    file: PathBuf,
    canonical: PathBuf,
    key: [u8; 32],
}

impl TargetReloader {
    pub(super) fn new(
        config: Arc<ClientConfig>,
        status: AgentStatus,
        file: PathBuf,
    ) -> Result<Self> {
        let mut key = [0; 32];
        OsRng.fill_bytes(&mut key);
        let canonical = if file.try_exists()? {
            file.canonicalize()?
        } else {
            let parent = file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            parent
                .canonicalize()?
                .join(file.file_name().context("missing config filename")?)
        };
        Ok(Self(Arc::new(Inner {
            config,
            status,
            file,
            canonical,
            key,
        })))
    }

    pub async fn reload(&self, dry_run: bool, expected: Option<String>) -> Result<Value> {
        use crate::diagnostics::Fields;
        let result = self.apply(dry_run, expected, None).await;
        let event = if dry_run {
            "config_preview"
        } else {
            "config_reload"
        };
        let log = &self.0.config.logger;
        match &result {
            Ok(summary) => log.info(
                event,
                Fields {
                    revision: summary["revision"].as_u64(),
                    code: Some(if dry_run { "validated" } else { "applied" }),
                    ..Fields::default()
                },
            ),
            Err(err) if err.is::<crate::config::InvalidChange>() => log.warn(event, Fields::code("invalid_config")),
            Err(err) => log.warn(
                event,
                Fields::code(match err.to_string().as_str() {
                    "target preview no longer matches" => "stale_preview",
                    "target reload busy" => "busy",
                    "service changes require an online compatible gateway" => "offline",
                    _ => "rejected_or_incomplete",
                }),
            ),
        }
        result
    }

    /// Return the last committed snapshot, even while a new one is being checked.
    pub fn store(&self) -> Result<Value> {
        let targets = self.0.status.targets();
        let store = targets.store.context("Store disabled. Set store_file and dynamic_services in the client configuration and restart")?;
        Ok(
            json!({"schema_version":1,"mode":"native","revision":store.revision(),"entries":store.entries()}),
        )
    }

    /// Apply one entry using the same writer and gateway confirmation as a file reload.
    pub async fn edit_store(
        &self,
        op: StoreEdit,
        expected: Option<u64>,
        dry_run: bool,
    ) -> Result<Value> {
        self.apply(dry_run, None, Some((op, expected))).await
    }

    async fn apply(
        &self,
        dry_run: bool,
        expected: Option<String>,
        edit: Option<(StoreEdit, Option<u64>)>,
    ) -> Result<Value> {
        ensure!(
            !dry_run || expected.is_none(),
            "preview does not accept a guard"
        );
        let inner = self.0.clone();
        let permit = inner.status.write_permit()?;
        let old = inner.status.targets();
        let revision = old.revision;
        let previous_default = old.default_compression;
        let previous_pool = old.pool_count;
        let prior_auto = old.auto_pool;
        let previous_access = old.access.clone();
        let editing = edit.is_some();
        let (permit, mut targets, changes, mac, registration, removed, details, publication) = tokio::task::spawn_blocking(move || {
            ensure!(inner.file.canonicalize().ok().as_ref() == Some(&inner.canonical), "configuration location changed");
            if let Some(active) = &old.store {
                active.check_disk()?;
            }
            let mut store = match edit {
                Some((op, expected)) => {
                    let active = old.store.as_ref().context(
                        "Store disabled. Set store_file and dynamic_services before starting the client"
                    )?;
                    Some(active.edit(op, expected)?)
                }
                None => old.store.clone(),
            };
            let (default_compression, pool_count, auto_pool, next, entries) = inner.config.target_changes(&inner.file, &inner.canonical, &old.routes, store.as_deref())
                .map_err(|error| crate::config::reload_error(error, editing))?;
            // Services and access travel separately on reload but must still
            // fit in a single login after a disconnect. Check before staging.
            let mux = inner.config.transport.multiplex();
            let offers: Vec<_> = next.iter().map(|s| super::offer(s, default_compression, mux)).collect();
            let prior_offers = old.offers(mux);
            if inner.status.has_tunnel() == Some(false)
                && (offers.iter().any(|s| s.work_policy().mode.multiplexed()) || (mux && !entries.is_empty()))
            {
                anyhow::bail!("services.multiplex requires a new control tunnel. Restart rfrpc to enable multiplexing");
            }
            if !offers.is_empty() && !prior_offers.is_empty() && previous_pool > 0 && pool_count > 0
                && super::Offer::standby_mode(&prior_offers, mux) != super::Offer::standby_mode(&offers, mux) {
                anyhow::bail!("services.multiplex changes the standby connection type. Restart rfrpc or first set transport.pool_count = 0");
            }
            let pool_changed = previous_pool != pool_count || prior_auto != auto_pool;
            ensure!(!pool_changed || inner.config.dynamic_pool,
                "transport.pool_count would change. Set an explicit unchanged pool_count or restart rfrpc with dynamic_pool = true");
            super::check_login_size(&super::login(&inner.config, &offers, default_compression, &entries, pool_count, auto_pool))?;
            let mut publication = None;
            if let (true, Some(before), Some(after)) = (editing, &old.store, &mut store) {
                let base = old.routes.len() - before.service_count();
                let access_base = old.access.len() - before.access_count();
                // Never apply pending main-file edits as a side effect of a Store write.
                ensure!(default_compression == previous_default && !pool_changed
                    && base == next.len() - after.service_count()
                    && old.routes[..base].iter().zip(&next).all(|(a,b)| Arc::ptr_eq(a,b))
                    && access_base == entries.len() - after.access_count()
                    && old.access[..access_base].iter().zip(&entries).all(|(a,b)| a.as_ref() == b),
                    "pending configuration changes. Apply 'rfrpc reload' separately");
                if !dry_run && before.revision() != after.revision() {
                    publication = Some(before.stage(after)?);
                }
            }
            let mut mac = Hmac::<Sha256>::new_from_slice(&inner.key).expect("valid key");
            mac.update(b"rfrp/native-services/6");
            let access = super::access::reconcile(&old.access, entries);
            let encoded = serde_json::to_vec(&access.iter().map(Arc::as_ref).collect::<Vec<_>>())?;
            mac.update(&(encoded.len() as u64).to_be_bytes());
            mac.update(&encoded);
            mac.update(&revision.to_be_bytes());
            mac.update(&(pool_count as u64).to_be_bytes());
            mac.update(&[u8::from(auto_pool)]);
            // Protect even a default masked by overrides or an empty list.
            mac.update(&serde_json::to_vec(&default_compression)?);
            let mut changes = Vec::new();
            let mut ports = Vec::new();
            let mut added = Vec::new();
            let mut plugins = Vec::new();
            let mut compression = Vec::new();
            let mut modes = Vec::new();
            let mut per_request = Vec::new();
            let removed: Vec<_> = old.routes.iter().filter(|a| !next.iter().any(|b| a.name == b.name))
                .map(|a| a.name.clone()).collect();
            let mut registration = old.routes.len() != next.len() || pool_changed;
            for (i, service) in next.iter().enumerate() {
                let existing = old.routes.iter().find(|a| a.name == service.name);
                let prior = existing.and_then(|a| a.port);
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
                if existing.is_none() || prior != service.port {
                    ensure!(service.kind.shared() || service.port == Some(0) || !old.routes.iter().any(|a| a.kind == service.kind && a.port == service.port), "port still in use");
                    if existing.is_none() { added.push(service.name.clone()); }
                    if !service.kind.private() {
                        ports.push(json!({"name": service.name, "from":prior, "to":service.port}));
                    }
                }
                let offer = &offers[i];
                if let Some(old) = existing.filter(|a| a.multiplex != service.multiplex) {
                    modes.push(json!({"name":service.name, "from":old.multiplex.unwrap_or(mux),
                        "to":service.multiplex.unwrap_or(mux), "inherited":service.multiplex.is_none()}));
                }
                mac.update(&[u8::from(service.multiplex.is_some())]);
                let inherited_change = service.compression.is_none() && previous_default != default_compression;
                if let Some(a) = existing.filter(|a| inherited_change || !a.same_compression(service)) {
                    let old_offer = super::offer(a, previous_default, mux);
                    compression.push(json!({
                        "name":service.name, "from":old_offer.policy(), "to":offer.policy(),
                        "inherited":service.compression.is_none(),
                    }));
                }
                let wire = serde_json::to_vec(offer)?;
                // Distinguish an explicit policy from an equal inherited one.
                mac.update(&[u8::from(service.compression.is_some())]);
                mac.update(&(wire.len() as u64).to_be_bytes());
                mac.update(&wire);
                if let Some(protocol)=service.proxy_protocol {mac.update(&serde_json::to_vec(&protocol)?);}
                if let Some(peer)=service.peer {mac.update(&serde_json::to_vec(&peer)?);}
                mac.update(&service.bandwidth_bytes().unwrap_or(0).to_be_bytes());
                mac.update(&(service.target.len() as u64).to_be_bytes());
                mac.update(service.target.as_bytes());
                registration |= prior_offers.get(i) != Some(offer);
                if existing.is_some_and(|a| inherited_change || !Arc::ptr_eq(a, service)) {
                    changes.push(service.name.clone());
                }
            }
            for a in old.routes.iter().filter(|a| !a.kind.private() && removed.contains(&a.name)) {
                ports.push(json!({"name":a.name, "from":a.port, "to":null}));
            }
            let targets = Targets { store, revision, default_compression, pool_count, auto_pool, routes: Arc::new(next), access };
            Ok::<_, anyhow::Error>((permit, targets, changes, mac, registration, removed,
                                    (added, ports, plugins, per_request, compression, modes), publication))
        }).await.context("target reload worker stopped")??;
        let (added, ports, plugins, per_request, compression, modes) = details;
        let default_changed = previous_default != targets.default_compression;
        let access_changed = !Arc::ptr_eq(&previous_access, &targets.access);
        let mut result = json!({"schema_version":1, "mode":"native", "revision":revision, "added": added,
                                "dry_run":dry_run, "changed":changes, "removed":removed,
                                "gateway_update":registration || access_changed, "ports":ports, "plugins":plugins,
                                "per_request":per_request, "multiplex_changes":modes, "compression_changes":compression});
        if access_changed {
            result["access_changes"] = super::access::diff(&previous_access, &targets.access);
        }
        if default_changed {
            result["default_compression_change"] = json!({
                "from":previous_default, "to":targets.default_compression,
            });
        }
        if prior_auto != targets.auto_pool {
            result["pool_mode_change"] = json!({"from":if prior_auto {"auto"} else {"fixed"},
                "to":if targets.auto_pool {"auto"} else {"fixed"}});
        }
        if previous_pool != targets.pool_count {
            result["pool_count_change"] = json!({"from":previous_pool, "to":targets.pool_count});
        }
        if editing {
            let store = targets.store.as_ref().unwrap();
            result["store_revision"] = store.revision().into();
            result["store_entries"] = store.entries().len().into();
        }
        if dry_run && !editing {
            result["preview_id"] = hex::encode(mac.finalize().into_bytes()).into();
        } else if !dry_run {
            if let Some(expected) = expected {
                let mut bytes = [0; 32];
                ensure!(
                    expected.len() == 64
                        && hex::decode_to_slice(expected, &mut bytes).is_ok()
                        && mac.verify_slice(&bytes).is_ok(),
                    "target preview no longer matches"
                );
            }
            if registration
                || access_changed
                || !changes.is_empty()
                || default_changed
                || publication.is_some()
            {
                let revision = revision
                    .checked_add(1)
                    .context("target revision exhausted")?;
                targets.revision = revision;
                if registration || access_changed || publication.is_some() {
                    let updater = self
                        .0
                        .status
                        .updater()
                        .context("service changes require an online compatible gateway")?;
                    let (result, ack) = oneshot::channel();
                    updater
                        .try_send(Update {
                            targets,
                            registration,
                            result,
                            publication,
                            _permit: permit,
                        })
                        .map_err(|_| anyhow::anyhow!("service update unavailable"))?;
                    if !ack.await.context("gateway session ended during service update. Check 'rfrpc info' before retrying")?? {
                        anyhow::bail!("Store applied but directory sync failed. Check the saved file before restarting")
                    }
                } else {
                    self.0.status.publish(targets);
                }
                result["revision"] = revision.into();
            }
        }
        Ok(result)
    }
}

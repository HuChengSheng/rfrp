//! Build the next credential table off the admission lock. Publish it with
//! affected session retirements and port updates in one critical section.
use super::*;
use crate::tls::auth::Server;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};

struct Change {
    action: &'static str,
    referenced: bool,
    retire: bool,
    ports_changed: bool,
}

struct Plan {
    next: Server,
    revision: u64,
    changes: BTreeMap<AccountId, Change>,
    global: bool,
    signature: Hmac<Sha256>,
}

fn summary(server: &Server) -> (usize, usize) {
    let mut enabled = 0;
    let mut disabled = 0;
    for id in server.user_ids() {
        if server.grant(id).is_some() {
            enabled += 1;
        } else {
            disabled += 1;
        }
    }
    (enabled, disabled)
}

fn describe(server: &Server, id: &AccountId, global: &[String]) -> Value {
    let explicit;
    let ranges = if server.user_inherits(id) {
        global
    } else {
        explicit = crate::token::port_ranges(server.user_ports(id));
        &explicit
    };
    let truncated = ranges.len() > 64;
    let ranges = &ranges[..ranges.len().min(64)];
    json!({
        "user": id.name(), "method": server.user_method(id),
        "enabled": server.grant(id).is_some(), "inherited": server.user_inherits(id),
        "allow_ports": ranges, "allow_ports_truncated": truncated,
    })
}

impl Plan {
    fn new(reloader: &GrantReloader, candidate: ServerConfig) -> Result<Self> {
        let (revision, tls_revision, channel) = {
            let inner = reloader.registry.0.lock().unwrap();
            (
                inner.user_revision,
                inner.tls_revision,
                inner.channel.clone(),
            )
        };
        let GatewayChannel::Accounts(old) = channel.as_ref() else {
            return Err(crate::config::reload::rejected("grants",
                "This gateway uses standalone device grants. The users command manages accounts",
                "Preview changes with 'rfrps reload grants --dry-run'."));
        };
        let next = old.with_users(
            candidate
                .auth
                .as_ref()
                .context("missing account settings")?,
        )?;
        let references: BTreeSet<_> = candidate
            .routes
            .iter()
            .flat_map(|r| r.users())
            .chain(candidate.private_services.iter().flat_map(|r| {
                std::iter::once(r.provider.as_str()).chain(r.allow.iter().map(String::as_str))
            }))
            .collect();
        let mut signature =
            Hmac::<Sha256>::new_from_slice(&reloader.preview_key).expect("HMAC key");
        signature.update(b"rfrp/native-users/v1");
        signature.update(&revision.to_be_bytes());
        signature.update(&tls_revision.to_be_bytes());
        signature.update(&reloader.route_summary().0.to_be_bytes());
        signature.update(&reloader.private_summary().0.to_be_bytes());
        let global = old.global_ports() != next.global_ports();
        let sign_ports = |mac: &mut Hmac<Sha256>, ports: &[u16]| {
            mac.update(&(ports.len() as u64).to_be_bytes());
            for port in ports {
                mac.update(&port.to_be_bytes());
            }
        };
        sign_ports(&mut signature, next.global_ports());
        let before: BTreeSet<_> = old.user_ids().collect();
        let after: BTreeSet<_> = next.user_ids().collect();
        let mut changes = BTreeMap::new();
        for &id in before.union(&after) {
            let prior = old.user_tag(id);
            let tag = next.user_tag(id);
            let ports_changed = old.user_ports(id) != next.user_ports(id);
            let action = if !after.contains(id) {
                "remove"
            } else if !before.contains(id) {
                "add"
            } else if tag != prior {
                match (prior, tag) {
                    (_, None) => "disable",
                    (None, _) => "enable",
                    _ => "rotate",
                }
            } else if old.delivery(id) != next.delivery(id) {
                if next.delivery(id).is_some() {
                    "renewal"
                } else {
                    "clear_renewal"
                }
            } else if ports_changed
                || old.user_inherits(id) != next.user_inherits(id)
                || old.user_method(id) != next.user_method(id)
            {
                "update"
            } else {
                continue;
            };
            let referenced = id.name().is_some_and(|name| references.contains(name));
            // Never publish tags, key material, subjects or file paths.
            signature.update(&serde_json::to_vec(&(
                id.name(),
                action,
                tag,
                next.user_method(id),
                next.user_inherits(id),
                referenced,
                next.delivery(id),
            ))?);
            if !next.user_inherits(id) {
                sign_ports(&mut signature, next.user_ports(id));
            }
            changes.insert(
                id.clone(),
                Change {
                    action,
                    referenced,
                    retire: prior != tag,
                    ports_changed,
                },
            );
        }
        Ok(Self {
            next,
            revision,
            changes,
            global,
            signature,
        })
    }

    fn ports(&self, inner: &Inner) -> Vec<ports::Change> {
        ports::collect(inner, |instance, endpoint| {
            let id = endpoint.owner.account.as_ref()?;
            if endpoint.events.is_none() || self.changes.get(id)?.retire {
                return None;
            }
            let before = inner.grant(instance, Some(id))?;
            let after = self.next.grant(id)?;
            (!Arc::ptr_eq(before, after)).then_some((before.as_ref(), after.as_ref()))
        })
    }
}

impl GrantReloader {
    pub fn user_summary(&self) -> Option<(u64, usize, usize)> {
        let (revision, channel) = {
            let inner = self.registry.0.lock().unwrap();
            (inner.user_revision, inner.channel.clone())
        };
        let GatewayChannel::Accounts(server) = channel.as_ref() else {
            return None;
        };
        let (enabled, disabled) = summary(server);
        Some((revision, enabled, disabled))
    }

    pub fn users(&self) -> Option<Value> {
        let (revision, channel, counts) = {
            let inner = self.registry.0.lock().unwrap();
            let mut counts = HashMap::new();
            for entry in inner.entries.values() {
                if let Some(id) = &entry.owner.account {
                    *counts.entry(id.clone()).or_insert(0) += 1;
                }
            }
            (inner.user_revision, inner.channel.clone(), counts)
        };
        let GatewayChannel::Accounts(server) = channel.as_ref() else {
            return None;
        };
        let global = crate::token::port_ranges(server.global_ports());
        let rows: Vec<_> = server
            .user_ids()
            .map(|id| {
                let mut row = describe(server, id, &global);
                row["sessions"] = counts.get(id).copied().unwrap_or(0).into();
                row
            })
            .collect();
        Some(json!({"revision": revision, "items": rows, "next_after": null}))
    }

    pub async fn reload_users(&self, preview: bool, expected: Option<&str>) -> Result<Value> {
        let (_permit, mut plan) = self
            .prepare(Scope::Users, preview, expected, Plan::new)
            .await?;
        let updates = plan.ports(&self.registry.0.lock().unwrap());
        plan.signature.update(&serde_json::to_vec(&updates)?);
        let listeners = ports::prepare(self, &updates, preview).await?;
        let mut rows = BTreeMap::new();
        let global = crate::token::port_ranges(plan.next.global_ports());
        for (id, change) in &plan.changes {
            let mut row = describe(&plan.next, id, &global);
            row["action"] = change.action.into();
            if change.referenced {
                if plan.next.grant(id).is_none() {
                    row["warning"] = "Referenced private or shared routes remain inactive".into();
                } else if matches!(change.action, "add" | "enable") {
                    row["warning"] =
                        "Existing private or shared routes will apply to this account".into();
                    ensure!(preview || expected.is_some(),
                        "review existing route references with rfrps reload users --dry-run, then apply with --if-preview");
                }
            }
            rows.insert(id.clone(), row);
        }
        let mut retiring = Vec::new();
        let mut notices = Vec::new();
        let mut applying = Vec::new();
        let (enabled, disabled) = summary(&plan.next);
        let changed = plan.global || !plan.changes.is_empty();
        let (revision, preview_id) = {
            let mut inner = self.registry.0.lock().unwrap();
            ensure!(
                inner.user_revision == plan.revision && updates == plan.ports(&inner),
                "sessions changed during account reload. Preview again"
            );
            let mut signature = plan.signature;
            for (id, change) in &plan.changes {
                let mut runs = Vec::new();
                let start = retiring.len();
                for entry in inner
                    .entries
                    .values()
                    .filter(|e| e.owner.account.as_ref() == Some(id))
                {
                    let pending = entry.events.is_none();
                    let retire = change.retire
                        || (pending && change.ports_changed)
                        || (entry.updates.is_none()
                            && entry
                                .ports
                                .iter()
                                .any(|p| !plan.next.grant(id).is_some_and(|g| g.allows(*p))));
                    runs.push((&entry.run, &entry.ports, pending, retire));
                    if retire {
                        retiring.push(entry.retire.clone());
                    } else if change.ports_changed {
                        if let Some(events) =
                            entry.events.as_ref().and_then(std::sync::Weak::upgrade)
                        {
                            notices.push((events, entry.run.clone(), id.clone()));
                        }
                    }
                }
                runs.sort_unstable();
                signature.update(&serde_json::to_vec(&(id.name(), &runs))?);
                let row = rows.get_mut(id).expect("changed account");
                row["sessions"] = runs.len().into();
                row["retiredSessions"] = (retiring.len() - start).into();
            }
            if let Some(expected) = expected {
                let mut bytes = [0; 32];
                ensure!(
                    expected.len() == 64
                        && hex::decode_to_slice(expected, &mut bytes).is_ok()
                        && signature.clone().verify_slice(&bytes).is_ok(),
                    "account preview changed. Run 'rfrps reload users --dry-run' again"
                );
            }
            let preview_id = hex::encode(signature.finalize().into_bytes());
            if !preview && changed {
                inner.user_revision = plan
                    .revision
                    .checked_add(1)
                    .context("account revision overflow")?;
                inner.channel = Arc::new(GatewayChannel::Accounts(plan.next));
                for signal in &retiring {
                    signal.send_replace(true);
                }
                applying = ports::publish_all(&inner, inner.user_revision, &updates, listeners);
            }
            (inner.user_revision, preview_id)
        };
        let mut result = json!({
            "scope": "users", "revision": revision, "changed": changed,
            "enabled": enabled, "disabled": disabled, "retiredSessions": retiring.len(),
            "globalPortsChanged": plan.global, "changes": rows.into_values().collect::<Vec<_>>(),
            "suspendedMappings": updates.iter().map(|u| u.suspended_count).sum::<usize>(),
            "resumedMappings": updates.iter().map(|u| u.bindings.len()).sum::<usize>(),
        });
        if preview {
            result["dryRun"] = true.into();
            result["previewId"] = preview_id.into();
            return Ok(result);
        }
        if expected.is_some() {
            result["appliedPreviewId"] = preview_id.into();
        }
        if let GatewayChannel::Accounts(server) = self.registry.channel().as_ref() {
            for (events, run, id) in notices {
                events.session_ports_changed(
                    &run,
                    &crate::token::port_ranges(server.user_ports(&id)),
                );
            }
        }
        timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(ports::finish_all(&mut applying), async {
                for signal in retiring {
                    signal.closed().await;
                }
            });
            result
        })
        .await
        .with_context(|| format!("account revision {revision} applied, session cleanup timed out"))?
        .with_context(|| format!("account revision {revision} applied, port update interrupted"))?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(registry: &Registry, name: &str) -> Admission {
        let inner = registry.0.lock().unwrap();
        let account = AccountId::User(name.to_owned());
        Admission {
            automatic: None,
            grant: inner.grant(name, Some(&account)).unwrap().clone(),
            tls_revision: inner.tls_revision,
            account: Some(account),
            method: "token",
            renewal: None,
        }
    }

    #[tokio::test]
    async fn in_flight_login_cannot_commit_or_delay_a_port_revocation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gateway.toml");
        let token = crate::token::generate()?;
        let save = |port: u16| {
            let cfg = format!(
                "[auth.users.team]\ntoken='{}'\nallow_ports=['{port}']\n",
                token.as_str()
            );
            std::fs::write(&path, cfg)
        };
        save(6000)?;
        let prepared = PreparedServer::new(ServerConfig::load(&path)?)?;
        let reload = prepared.grant_reloader(path.clone());
        let registry = &prepared.registry;
        let stale = account(registry, "team");
        let (tx, _rx) = mpsc::channel(1);
        let offer: Offer = serde_json::from_value(json!({"name":"docs", "port":6000}))?;
        let options = SessionOptions {
            dynamic_ports: true,
            ..Default::default()
        };
        let (mut lease, _pool) =
            registry.claim_with_policy("desk", &stale, "run", &[offer], tx, options)?;
        save(6001)?;
        let preview = reload.reload_users(true, None).await?;
        assert_eq!(preview["retiredSessions"], 1);
        assert_eq!(preview["suspendedMappings"], 0);
        let done = async {
            lease.retired.changed().await?;
            ensure!(
                lease.grant_for_update().is_err(),
                "retired registration is still active"
            );
            drop(lease);
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(
            reload.reload_users(false, preview["previewId"].as_str()),
            done
        )?;
        assert!(account(registry, "team").allows(6001));
        Ok(())
    }

    #[tokio::test]
    async fn account_delivery_cannot_register_or_open_work_for_a_live_instance() -> Result<()> {
        let token = crate::token::generate()?;
        let cfg = format!("[auth.users.team]\ntoken='{}'\n", token.as_str());
        let prepared = PreparedServer::new(ServerConfig::parse(
            std::path::Path::new("gateway.toml"),
            &cfg,
        )?)?;
        let registry = &prepared.registry;
        let (tx, _rx) = mpsc::channel(1);
        let mut old = account(registry, "team");
        // A delivery admission references the current grant too. Its special
        // purpose must be checked even if grant pointers and run IDs match.
        old.renewal = Some(([9; 32], 1));
        assert!(registry
            .claim("desk", &old, "run", &[], tx.clone())
            .is_err());
        let active = account(registry, "team");
        let _lease = registry.claim("desk", &active, "run", &[], tx)?;
        assert!(registry
            .access("desk", Source::Independent(&old), "run")
            .is_err());
        assert!(registry.delivery("desk", &old).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn stale_handshakes_cannot_claim_login_or_work_after_rotation_and_rollback() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gw.toml");
        let file = dir.path().join("alpha.key");
        let old = crate::token::generate()?;
        std::fs::write(&file, old.as_bytes())?;
        std::fs::write(
            dir.path().join("beta.key"),
            crate::token::generate()?.as_bytes(),
        )?;
        let config = "[auth.users.alpha]\ntoken_file='alpha.key'\n[auth.users.beta]\ntoken_file='beta.key'\n";
        std::fs::write(&path, config)?;
        let prepared = PreparedServer::new(ServerConfig::load(&path)?)?;
        let reload = prepared.grant_reloader(path);
        let registry = &prepared.registry;
        let stale = account(registry, "alpha");
        let unchanged = account(registry, "beta");
        std::fs::write(&file, crate::token::generate()?.as_bytes())?;
        let preview = reload.reload_users(true, None).await?;
        let (tx, _rx) = mpsc::channel(2);
        let lease = registry.claim("alpha", &stale, "new-run", &[], tx.clone())?;
        assert!(reload
            .reload_users(false, preview["previewId"].as_str())
            .await
            .is_err());
        assert!(!*lease.retired.borrow());
        drop(lease);
        assert_eq!(reload.reload_users(false, None).await?["revision"], 2);
        std::fs::write(&file, old.as_bytes())?;
        assert_eq!(reload.reload_users(false, None).await?["revision"], 3);
        assert!(registry
            .claim("alpha", &stale, "late", &[], tx.clone())
            .is_err());
        let fresh = account(registry, "alpha");
        let _live = registry.claim("alpha", &fresh, "current", &[], tx.clone())?;
        let _other = registry.claim("beta", &unchanged, "keep", &[], tx)?;
        assert!(registry
            .access("alpha", Source::Independent(&stale), "current")
            .is_err());
        assert!(registry
            .access("alpha", Source::Independent(&fresh), "current")
            .is_ok());
        assert!(registry
            .access("alpha", Source::Independent(&unchanged), "current")
            .is_err());
        let work = Work::Standby {
            mode: WorkMode::Independent,
            requested: 1,
            revision: None,
            limit_revision: None,
            wire: Box::new(tokio::io::duplex(64).0),
        };
        assert!(registry
            .dispatch("alpha", Source::Independent(&stale), "current", work)
            .is_err());
        Ok(())
    }
}

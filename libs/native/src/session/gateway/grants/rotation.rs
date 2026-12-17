//! Publish a fully verified native TLS identity under the admission lock.
//! File names come only from the startup configuration, never from IPC.
use super::*;
use crate::tls::ServerIdentity;
use hmac::{Hmac, Mac};
use sha2::Sha256;

impl GrantReloader {
    pub fn tls_status(&self) -> Option<Value> {
        let (channel, revision, last, renewal) = {
            let inner = self.registry.0.lock().unwrap();
            (inner.channel.clone(), inner.tls_revision, inner.last_tls_reload.clone(), inner.renewal.clone())
        };
        if let GatewayChannel::Token(server) = &*channel {
            let cert = server.current();
            let expiry = cert.validity_period().map(|(_, end)| end);
            return Some(json!({
                "revision":revision, "clientCaCount":0,
                "certificate":cert.snapshot((now_ms() / 1000) as i64),
                "lastReload":last,
                "renewal":{"automatic":self.config.tls.is_none(),
                    "renewAtUnix":expiry.filter(|_|self.config.tls.is_none()).map(|end|end - 30*86400)}
            }));
        }
        let GatewayChannel::Mtls(active) = &*channel else { return None };
        Some(json!({
            "revision":revision, "clientCaCount":active.roots.len(),
            "certificate":active.certificate.snapshot((now_ms() / 1000) as i64),
            "lastReload":last, "renewal":renewal,
        }))
    }

    pub async fn preview_tls(&self, reconnect: bool) -> Result<Value> {
        self.rotate(true, reconnect, None).await
    }

    pub async fn reload_tls(&self, reconnect: bool, expected: Option<&str>) -> Result<Value> {
        self.rotate(false, reconnect, expected).await
    }

    async fn rotate(&self, preview: bool, reconnect: bool, expected: Option<&str>) -> Result<Value> {
        ensure!(self.config.tls.is_some(), "reload tls requires native mutual TLS");
        let permit = Arc::new(self.writer.clone().try_acquire_owned()
            .context("another native reload is in progress")?);
        let current = {
            let mut inner = self.registry.0.lock().unwrap();
            if !preview {
                inner.last_tls_reload = Some(ReloadStatus {
                    phase: "validating", revision: inner.tls_revision, guarded: expected.is_some(),
                    started_at_unix_ms: now_ms(), finished_at_unix_ms: None, retired_sessions: None,
                });
            }
            inner.channel.clone()
        };
        let _attempt = (!preview).then(|| Attempt { registry: &self.registry, tls: true });
        let GatewayChannel::Mtls(active) = &*current else { bail!("reload tls requires native mutual TLS") };
        let config = self.config.clone();
        let held = permit.clone();
        let read = tokio::task::spawn_blocking(move || {
            let _held = held;
            let files = config.tls.as_ref().context("missing native TLS settings")?;
            ServerIdentity::load(files, config.gateway_ca_file.as_deref(), true)
                .context("invalid native TLS certificate, key or CA bundle")
        });
        let candidate = timeout(Duration::from_secs(5), read).await
            .context("TLS validation timed out, identity unchanged")?
            .context("TLS validation task failed")??;
        ensure!(!active.names.is_empty() && active.names == candidate.names,
                "replacement must match the active gateway DNS and IP names");
        let added: Vec<_> = candidate.roots.difference(&active.roots).map(hex::encode).collect();
        let removed: Vec<_> = active.roots.difference(&candidate.roots).map(hex::encode).collect();
        let chain_changed = active.chain_hash != candidate.chain_hash;
        let added_issuers: Vec<_> = candidate.issuers.difference(&active.issuers).map(hex::encode).collect();
        let removed_issuers: Vec<_> = active.issuers.difference(&candidate.issuers).map(hex::encode).collect();
        let changed = chain_changed || !added.is_empty() || !removed.is_empty()
            || !added_issuers.is_empty() || !removed_issuers.is_empty();
        let cert = candidate.certificate;
        let count = candidate.roots.len();
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.preview_key).expect("HMAC key");
        mac.update(b"rfrp/native-tls/v1");
        mac.update(&[u8::from(reconnect)]);
        mac.update(&candidate.chain_hash);
        mac.update(&(count as u64).to_be_bytes());
        for root in &candidate.roots { mac.update(root); }
        mac.update(&(candidate.issuers.len() as u64).to_be_bytes());
        for issuer in &candidate.issuers { mac.update(issuer); }
        let (revision, preview_id, retiring) = {
            let mut inner = self.registry.0.lock().unwrap();
            mac.update(&inner.tls_revision.to_be_bytes());
            mac.update(&inner.revision.to_be_bytes());
            let mut retiring: Vec<_> = inner.entries.values()
                .filter(|e| reconnect || !removed.is_empty() || *e.retire.borrow())
                .map(|e| (e.run.clone(), e.retire.clone())).collect();
            retiring.sort_unstable_by(|a,b| a.0.cmp(&b.0));
            for (run, _) in &retiring {
                mac.update(&(run.len() as u64).to_be_bytes());
                mac.update(run.as_bytes());
            }
            if let Some(id) = expected {
                let expected = hex::decode(id).context("invalid TLS preview ID")?;
                mac.clone().verify_slice(&expected).map_err(|_| anyhow::anyhow!(
                    "TLS preview changed, run 'rfrps reload tls --dry-run' again"))?;
            }
            let id = hex::encode(mac.finalize().into_bytes());
            if !preview {
                if changed || reconnect {
                    inner.tls_revision = inner.tls_revision.checked_add(1).context("TLS revision overflow")?;
                    inner.channel = Arc::new(GatewayChannel::Mtls(candidate));
                }
                // The client chain isn't retained after authentication.
                // When an anchor disappears, reauthenticate every session.
                for (_, signal) in &retiring { signal.send_replace(true); }
                let revision = inner.tls_revision;
                let status = inner.last_tls_reload.as_mut().expect("active TLS reload");
                status.phase = "retiring";
                status.revision = revision;
                status.retired_sessions = Some(retiring.len());
            }
            (inner.tls_revision, id, retiring)
        };
        let mut result = json!({
            "revision":revision, "changed":changed, "chainChanged":chain_changed, "reconnect":reconnect,
            "previousSha256":hex::encode(active.certificate.fingerprint()),
            "certificate":cert.snapshot((now_ms()/1000) as i64),
            "clientCaCount":count, "addedClientCAs":added, "removedClientCAs":removed,
            "addedGatewayCAs":added_issuers, "removedGatewayCAs":removed_issuers,
            "retiredSessions":retiring.len(),
        });
        if preview {
            result["dryRun"] = true.into();
            result["previewId"] = preview_id.into();
            return Ok(result);
        }
        if expected.is_some() { result["appliedPreviewId"] = preview_id.into(); }
        timeout(Duration::from_secs(5), async {
            for (_, signal) in retiring { signal.closed().await; }
        }).await.with_context(|| format!("TLS revision {revision} applied, session cleanup timed out"))?;
        self.registry.0.lock().unwrap().last_tls_reload.as_mut().expect("active TLS reload").phase =
            if changed || reconnect { "applied" } else { "unchanged" };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_revision_fences_login_standby_and_work_even_after_rollback() {
        let grant = serde_json::from_value(json!({"name":"edge", "ports":[6000]})).unwrap();
        let registry = Registry::new(vec![grant]);
        let old = registry.grant("edge");
        registry.0.lock().unwrap().tls_revision += 2;
        let (tx, mut rx) = mpsc::channel(2);
        assert!(registry.claim("edge", &old, "stale", &[], tx.clone()).is_err());
        let current = registry.grant("edge");
        let _lease = registry.claim("edge", &current, "fresh", &[], tx).unwrap();
        let spare = || Work::Standby { requested: 1, revision: None, limit_revision:None, wire: Box::new(tokio::io::duplex(64).0) };
        let work = Work::OnDemand { service:"app".into(), ticket:"ticket".into(), ready:true, backend:None,
                                    wire:Box::new(tokio::io::duplex(64).0) };
        assert!(registry.dispatch("edge", &old, "fresh", spare()).is_err());
        assert!(registry.dispatch("edge", &old, "fresh", work).is_err());
        assert!(rx.try_recv().is_err());
        registry.dispatch("edge", &current, "fresh", spare()).unwrap();
        assert!(rx.try_recv().is_ok());
    }
}

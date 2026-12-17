//! Gateway-wide native compression policy. A writer validates every current
//! offer before publishing. Individual sessions resume admission after ACK.
use super::*;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::sync::oneshot;

pub(in crate::session::gateway) struct Change {
    pub revision: u64,
    pub policy: Compression,
    pub ack: oneshot::Sender<()>,
}

pub(super) struct PendingAck {
    pub(super) retire: Option<watch::Sender<bool>>,
    pub(super) ack: oneshot::Receiver<()>,
}

impl PendingAck {
    pub(super) async fn finish(&mut self) -> bool {
        if (&mut self.ack).await.is_err() { return false; }
        self.retire = None;
        true
    }
}

impl Drop for PendingAck {
    fn drop(&mut self) {
        // A slow client must renegotiate before it can accept any new work.
        if let Some(retire) = &self.retire { retire.send_replace(true); }
    }
}

pub(super) enum AttemptGuard {
    Compression(Registry),
    Pool(Registry),
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        let registry = match &*self { Self::Compression(r) | Self::Pool(r) => r };
        let mut inner = registry.0.lock().unwrap();
        let status = match &*self {
            Self::Compression(_) => &mut inner.last_compression,
            Self::Pool(_) => &mut inner.last_pool_reload,
        }.as_mut().expect("admitted policy update");
        if status.phase == "validating" { status.phase = "rejected"; }
        if status.phase == "confirming" { status.phase = "confirmation_incomplete"; }
        status.finished_at_unix_ms = Some(now_ms());
    }
}

impl GrantReloader {
    pub fn compression_status(&self) -> Value {
        let inner = self.registry.0.lock().unwrap();
        json!({"compression":inner.compression, "revision":inner.compression_revision,
               "lastReload":inner.last_compression,
               "eligibleSessions":inner.entries.values().filter(|e| e.compression.is_some()).count(),
               "sessions":inner.entries.len()})
    }

    pub async fn reload_compression(&self, preview: bool, expected: Option<&str>) -> Result<Value> {
        ensure!(!preview || expected.is_none(), "preview does not accept a guard");
        let permit = Arc::new(self.writer.clone().try_acquire_owned()
            .context("another native reload is in progress")?);
        let (old, revision, grants, limit) = {
            let mut inner = self.registry.0.lock().unwrap();
            if !preview {
                inner.last_compression = Some(ReloadStatus {
                    phase:"validating", revision:inner.compression_revision, guarded:expected.is_some(),
                    started_at_unix_ms:now_ms(), finished_at_unix_ms:None, retired_sessions:None,
                });
            }
            (inner.compression, inner.compression_revision, inner.policy.clone(), inner.pool_limit)
        };
        let _attempt = (!preview).then(|| AttemptGuard::Compression(self.registry.clone()));
        let config = self.config.clone();
        let path = self.path.clone();
        let held = permit.clone();
        let read = tokio::task::spawn_blocking(move || {
            let _held = held;
            let mut candidate = ServerConfig::load(&path).context("invalid gateway configuration")?;
            let next = candidate.transport.compression;
            ensure!(candidate.transport.pool_limit() == limit, "only transport.compression can change");
            candidate.transport.pool_count = config.transport.pool_count;
            candidate.transport.compression = config.transport.compression;
            ensure!(config.same_server(&candidate), "only transport.compression can change");
            let supplied = Policy::new(candidate.grants, Some(&grants));
            ensure!(grants.by_name.len() == supplied.by_name.len()
                && grants.by_name.iter().all(|(name,g)| supplied.by_name.get(name).is_some_and(|v| Arc::ptr_eq(v,g))),
                "grants changed, reload them separately");
            Ok::<_, anyhow::Error>(next)
        });
        let next = timeout(Duration::from_secs(5), read).await.context("compression validation timed out")?
            .context("compression validation task failed")??;
        let mut pending = Vec::new();
        let mut result = {
            let mut inner = self.registry.0.lock().unwrap();
            let changed = old != next;
            let mut sessions: Vec<_> = inner.entries.values().collect();
            sessions.sort_unstable_by_key(|e| &e.run);
            let mut mac = Hmac::<Sha256>::new_from_slice(&self.preview_key).expect("HMAC key");
            mac.update(b"rfrp/native-compression/v1");
            mac.update(&revision.to_be_bytes());
            mac.update(&inner.revision.to_be_bytes());
            mac.update(&serde_json::to_vec(&next)?);
            let mut affected = 0usize;
            for entry in &sessions {
                ensure!(!*entry.retire.borrow(), "client retirement in progress");
                ensure!(!changed || entry.compression.is_some(),
                        "all connected clients must enable dynamic_compression");
                mac.update(entry.run.as_bytes());
                mac.update(&serde_json::to_vec(&entry.offers)?);
                for offer in &entry.offers {
                    let before = codec::negotiate(offer.compression, old, offer.compressible)?;
                    let after = codec::negotiate(offer.compression, next, offer.compressible)
                        .context("compression change conflicts with a registered service")?;
                    affected += usize::from(before != after);
                }
            }
            let id = hex::encode(mac.finalize().into_bytes());
            ensure!(expected.is_none_or(|v| v == id), "compression preview changed, run 'rfrps reload compression --dry-run' again");
            let mut data = json!({"scope":"compression","previous":old,"compression":next,
                "changed":changed,"revision":revision,"sessions":sessions.len(),"affectedServices":affected});
            if preview {
                data["dryRun"] = true.into();
                data["previewId"] = id.into();
                return Ok(data);
            }
            if expected.is_some() { data["appliedPreviewId"] = id.into(); }
            if changed {
                let updated = revision.checked_add(1).context("compression revision overflow")?;
                // Reserve all mailboxes before touching any session. New
                // logins take their initial policy under this same lock.
                let slots = sessions.iter().map(|entry| {
                    let slot = entry.compression.as_ref().context("missing client capability")?
                        .clone().try_reserve_owned().map_err(|_| anyhow::anyhow!("compression update busy"))?;
                    Ok::<_, anyhow::Error>((slot, entry.retire.clone(), entry.stats.clone()))
                }).collect::<Result<Vec<_>>>()?;
                inner.compression = next;
                inner.compression_revision = updated;
                data["revision"] = updated.into();
                for (slot, retire, stats) in slots {
                    stats.compression.lock().unwrap().pending_revision = Some(updated);
                    let (ack, rx) = oneshot::channel();
                    pending.push(PendingAck { retire:Some(retire), ack:rx });
                    slot.send(Change { revision:updated, policy:next, ack });
                }
                let status = inner.last_compression.as_mut().unwrap();
                status.phase = "confirming";
                status.revision = updated;
            }
            data
        };
        let _ = timeout(Duration::from_secs(5),
            futures::future::join_all(pending.iter_mut().map(PendingAck::finish))).await;
        let retired = pending.iter().filter(|ack| ack.retire.is_some()).count();
        drop(pending);
        let mut inner = self.registry.0.lock().unwrap();
        let status = inner.last_compression.as_mut().unwrap();
        status.retired_sessions = Some(retired);
        status.phase = if retired != 0 { "confirmation_incomplete" }
            else if next == old { "unchanged" } else { "applied" };
        result["retiredSessions"] = retired.into();
        ensure!(retired == 0, "compression policy applied, {retired} unconfirmed sessions retired. Check 'rfrps info -j'");
        Ok(result)
    }
}

//! Publish the per-session ceiling without replacing any assigned work.
use super::*;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::sync::oneshot;

struct PendingAck {
    retire: Option<watch::Sender<bool>>,
    ack: oneshot::Receiver<()>,
}

impl PendingAck {
    async fn finish(&mut self) -> bool {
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

struct AttemptGuard(Registry);

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        let Self(registry) = self;
        let mut inner = registry.0.lock().unwrap();
        let status = inner.last_pool_reload.as_mut().expect("admitted pool update");
        if status.phase == "validating" { status.phase = "rejected"; }
        if status.phase == "confirming" { status.phase = "confirmation_incomplete"; }
        status.finished_at_unix_ms = Some(now_ms());
    }
}

pub(in crate::session::gateway) struct Change {
    pub revision: u64,
    pub limit: usize,
    pub ack: oneshot::Sender<()>,
}

// A spare with an Open in transit is no longer idle, but resetting the
// client's slots could still cancel it. Hold a reservation through Work.
#[derive(Default)]
pub(in crate::session::gateway) struct Gate {
    assigning: usize,
    pub changing: bool,
}

pub(in crate::session::gateway) struct Assignment(Arc<Mutex<Gate>>);

impl Drop for Assignment {
    fn drop(&mut self) {
        self.0.lock().unwrap().assigning -= 1;
    }
}

impl Gate {
    pub fn take(gate: &Arc<Mutex<Self>>, pool: &mut pool::Pool) -> Option<(Wire, Option<Assignment>)> {
        let mut state = gate.lock().unwrap();
        if state.changing { return None; }
        let wire = pool.take()?;
        state.assigning += 1;
        Some((wire, Some(Assignment(gate.clone()))))
    }
}

impl GrantReloader {
    pub fn pool_status(&self) -> Value {
        let inner = self.registry.0.lock().unwrap();
        json!({"limit":inner.pool_limit, "revision":inner.pool_revision,
               "lastReload":inner.last_pool_reload,
               "eligibleSessions":inner.entries.values().filter(|e| e.pool_limit.is_some()).count(),
               "sessions":inner.entries.len()})
    }

    pub async fn reload_pool(&self, preview: bool, expected: Option<&str>) -> Result<Value> {
        ensure!(!preview || expected.is_none(), "preview does not accept a guard");
        let permit = Arc::new(self.writer.clone().try_acquire_owned()
            .context("another native reload is in progress")?);
        let (old, revision) = {
            let mut inner = self.registry.0.lock().unwrap();
            if !preview {
                inner.last_pool_reload = Some(ReloadStatus {
                    phase:"validating", revision:inner.pool_revision, guarded:expected.is_some(),
                    started_at_unix_ms:now_ms(), finished_at_unix_ms:None, retired_sessions:None,
                });
            }
            (inner.pool_limit, inner.pool_revision)
        };
        let _attempt = (!preview).then(|| AttemptGuard(self.registry.clone()));
        let reloader = self.clone();
        let held = permit.clone();
        let read = tokio::task::spawn_blocking(move || {
            let _held = held;
            Ok::<_, anyhow::Error>(reloader.candidate(Scope::Pool)?.transport.pool_limit())
        });
        let next = timeout(Duration::from_secs(5), read).await.context("pool validation timed out")?
            .context("pool validation task failed")??;
        let mut pending = Vec::new();
        let mut result = {
            let mut inner = self.registry.0.lock().unwrap();
            let changed = old != next;
            let mut sessions: Vec<_> = inner.entries.values().filter(|e| !e.access.is_closed()).collect();
            sessions.sort_unstable_by_key(|e| &e.run);
            let mut mac = Hmac::<Sha256>::new_from_slice(&self.preview_key).expect("HMAC key");
            mac.update(b"rfrp/native-pool-limit/v1");
            mac.update(&revision.to_be_bytes());
            mac.update(&inner.revision.to_be_bytes());
            mac.update(&(next as u64).to_be_bytes());
            let mut affected = 0;
            let mut before = 0;
            let mut after = 0;
            for entry in &sessions {
                ensure!(!*entry.retire.borrow(), "client retirement in progress");
                if changed && entry.pool_limit.is_none() {
                    return Err(crate::config::reload::rejected("transport.pool_count",
                        "All connected clients must enable dynamic_pool_limit before a live pool limit change",
                        "Set dynamic_pool_limit = true at the top of each affected client file, restart rfrpc and preview 'rfrps reload pool --dry-run' again."));
                }
                let policy = *entry.stats.policy.lock().unwrap();
                ensure!(!changed || !policy.pending, "client pool update in progress");
                mac.update(entry.run.as_bytes());
                mac.update(&serde_json::to_vec(&policy)?);
                let requested = policy.requested.unwrap_or(0);
                let prior = entry.stats.target.load(Ordering::Acquire);
                mac.update(&(prior as u64).to_be_bytes());
                let target = if !changed { prior } else if entry.pool_allowed { requested.min(next) } else { 0 };
                before += prior;
                after += target;
                affected += usize::from(prior != target);
            }
            let id = hex::encode(mac.finalize().into_bytes());
            ensure!(expected.is_none_or(|v| v == id), "pool preview changed, run 'rfrps reload pool --dry-run' again");
            let mut data = json!({"scope":"pool","previous":old,"limit":next,
                "changed":changed,"revision":revision,"sessions":sessions.len(),
                "affectedSessions":affected,"previousTarget":before,"target":after});
            if preview {
                data["dryRun"] = true.into();
                data["previewId"] = id.into();
                return Ok(data);
            }
            if expected.is_some() { data["appliedPreviewId"] = id.into(); }
            if changed {
                let updated = revision.checked_add(1).context("pool revision overflow")?;
                // Lock all assignment gates in run order, before publishing.
                // No partial changes if any client is still assigning a spare.
                let mut slots = sessions.iter().map(|entry| {
                    let slot = entry.pool_limit.as_ref().context("missing client capability")?
                        .clone().try_reserve_owned().map_err(|_| anyhow::anyhow!("pool update busy"))?;
                    let gate = entry.gate.lock().unwrap();
                    ensure!(gate.assigning == 0 && !gate.changing, "standby assignment in progress, retry reload");
                    let limit = if entry.pool_allowed { next } else { 0 };
                    Ok::<_, anyhow::Error>((slot, entry.retire.clone(), gate, limit))
                }).collect::<Result<Vec<_>>>()?;
                for (_, _, gate, _) in &mut slots { gate.changing = true; }
                for (slot, retire, _gate, limit) in slots {
                    let (ack, rx) = oneshot::channel();
                    pending.push(PendingAck { retire:Some(retire), ack:rx });
                    slot.send(Change { revision:updated, limit, ack });
                }
                inner.pool_limit = next;
                inner.pool_revision = updated;
                data["revision"] = updated.into();
                let status = inner.last_pool_reload.as_mut().unwrap();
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
        let status = inner.last_pool_reload.as_mut().unwrap();
        status.retired_sessions = Some(retired);
        status.phase = if retired != 0 { "confirmation_incomplete" }
            else if next == old { "unchanged" } else { "applied" };
        result["retiredSessions"] = retired.into();
        ensure!(retired == 0, "pool limit applied, {retired} unconfirmed sessions retired. Check 'rfrps info -j'");
        Ok(result)
    }
}

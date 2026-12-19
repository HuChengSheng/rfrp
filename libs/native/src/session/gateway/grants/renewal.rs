//! Optional activation of externally issued native gateway certificates.
//! This watcher cannot authorize devices, change CA policy or retire sessions.
use super::*;
use crate::tls::ServerIdentity;
use crate::diagnostics::{Logger, Fields};

const PERIOD: Duration = Duration::from_secs(5);

#[derive(Clone, Default, serde::Serialize)]
pub(super) struct Status {
    checks: u64,
    applied: u64,
    rejected: u64,
    last_check_unix_ms: Option<u64>,
    last_applied_revision: Option<u64>,
    last_result: Option<&'static str>,
}

impl Registry {
    pub(in crate::session::gateway) async fn watch_renewals(
        &self, cfg: Arc<ServerConfig>, writer: Arc<Semaphore>,
    ) {
        loop {
            tokio::time::sleep(PERIOD).await;
            let active = self.0.lock().unwrap().channel.clone();
            let config = cfg.clone();
            // Only one reader can exist. Never hold the manual writer while
            // reading files or allow a delayed read to supersede an operator.
            let mut reader = tokio::task::spawn_blocking(move || {
                rotation::read_identity(&config)
            });
            let candidate = match timeout(PERIOD, &mut reader).await {
                Ok(Ok(Ok(candidate))) => candidate,
                Ok(_) => {
                    self.note(&cfg.logger, &active, "invalid_credentials");
                    continue;
                }
                Err(_) => {
                    self.note(&cfg.logger, &active, "read_timeout");
                    // Do not queue more tasks behind a stalled filesystem.
                    let _ = reader.await;
                    continue;
                }
            };
            let Ok(_guard) = writer.try_acquire() else { continue };
            self.activate(&cfg.logger, &active, candidate);
        }
    }

    fn note(&self, log: &Logger, active: &Arc<GatewayChannel>, result: &'static str) {
        let mut inner = self.0.lock().unwrap();
        if !Arc::ptr_eq(&inner.channel, active) { return; }
        let revision = inner.tls_revision;
        let report = inner.renewal.record(result, revision);
        drop(inner);
        if report {
            if log.enabled() {
                log.warn("tls_auto_reload", Fields { revision: Some(revision), ..Fields::code(result) });
            } else {
                eprintln!("native TLS auto reload: {result}, revision={revision}");
            }
        }
    }

    fn activate(&self, log: &Logger, active: &Arc<GatewayChannel>, candidate: ServerIdentity) {
        let Some(previous) = active.file_identity() else { return };
        if candidate.roots != previous.roots || candidate.issuers != previous.issuers {
            return self.note(log, active, "manual_ca_change_required");
        }
        if candidate.names.is_empty() || candidate.names != previous.names {
            return self.note(log, active, "name_mismatch");
        }
        if candidate.chain_hash == previous.chain_hash {
            return self.note(log, active, "unchanged");
        }
        let Some((_, old_end)) = previous.certificate.validity_period() else {
            return self.note(log, active, "unknown_validity");
        };
        let Some((_, new_end)) = candidate.certificate.validity_period() else {
            return self.note(log, active, "unknown_validity");
        };
        if new_end <= old_end {
            return self.note(log, active, "not_extended");
        }
        let Ok(replacement) = active.replace_identity(candidate) else {
            return self.note(log, active, "invalid_credentials");
        };
        let mut inner = self.0.lock().unwrap();
        if !Arc::ptr_eq(&inner.channel, active) { return; }
        let Some(revision) = inner.tls_revision.checked_add(1) else {
            drop(inner);
            return self.note(log, active, "revision_exhausted");
        };
        inner.channel = Arc::new(replacement);
        inner.tls_revision = revision;
        inner.renewal.record("applied", revision);
        drop(inner);
        if log.enabled() {
            log.info("tls_auto_reload", Fields { revision: Some(revision), ..Fields::code("applied") });
        } else {
            eprintln!("native TLS auto reload: applied, revision={revision}");
        }
    }
}

impl Status {
    fn record(&mut self, result: &'static str, revision: u64) -> bool {
        self.checks = self.checks.saturating_add(1);
        self.last_check_unix_ms = Some(now_ms());
        match result {
            "applied" => {
                self.applied = self.applied.saturating_add(1);
                self.last_applied_revision = Some(revision);
            }
            "unchanged" => {}
            _ => self.rejected = self.rejected.saturating_add(1),
        }
        self.last_result.replace(result) != Some(result) && result != "unchanged"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renewal_status_preserves_last_activation_across_failures() {
        let mut status = Status::default();
        assert!(status.record("applied", 2));
        assert!(!status.record("unchanged", 2));
        assert!(status.record("invalid_credentials", 3));
        assert!(!status.record("invalid_credentials", 3));
        assert_eq!((status.checks, status.applied, status.rejected), (4, 1, 2));
        assert_eq!(status.last_applied_revision, Some(2));
    }
}

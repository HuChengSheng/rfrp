//! One resolver shared by all frp transports, including the QUIC config clone.
//! The client verifier, issuer and paths are fixed at startup.
use anyhow::{ensure, Context, Result};
use rfrp_native::tls::{Certificate, GatewayIssuer, VerifiedGatewayKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fmt, path::{Path, PathBuf}, sync::{Arc, RwLock}, time::Duration};
use tokio::sync::Semaphore;
use tokio_rustls::rustls::{server::{ClientHello, ResolvesServerCert}, sign::CertifiedKey};

struct Active {
    identity: VerifiedGatewayKey,
    revision: u64,
    last: Value,
}

pub(crate) struct Rotation {
    active: RwLock<Active>,
    writer: Arc<Semaphore>,
    issuer: GatewayIssuer,
    cert: PathBuf,
    key: PathBuf,
    instance: [u8; 32],
    clients: usize,
    log: rfrp_config::logging::Log,
}

impl fmt::Debug for Rotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("frp transport certificate resolver")
    }
}

impl ResolvesServerCert for Rotation {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.active.read().unwrap().identity.key.clone())
    }
}

impl Rotation {
    pub fn new(ca: &Path, cert: &Path, key: &Path, clients: usize,
               log: rfrp_config::logging::Log) -> Result<Arc<Self>> {
        let issuer = GatewayIssuer::load(ca).context("invalid rfrpGatewayCAFile")?;
        let identity = issuer.verify(cert, key).context("invalid gateway TLS identity for rotation")?;
        Ok(Arc::new(Self {
            active: RwLock::new(Active { identity, revision: 1, last: Value::Null }),
            writer: Arc::new(Semaphore::new(1)),
            issuer, cert: cert.to_owned(), key: key.to_owned(),
            instance: rand::random(), clients, log,
        }))
    }

    pub fn certificate(&self) -> Certificate {
        self.active.read().unwrap().identity.certificate
    }

    pub fn add_info(&self, data: &mut Value) {
        let active = self.active.read().unwrap();
        data["config"]["tlsRevision"] = active.revision.into();
        data["config"]["clientCaCount"] = self.clients.into();
        data["config"]["tlsReloadEnabled"] = true.into();
        data["certificates"]["transport"] = active.identity.certificate.snapshot(jiff::Timestamp::now().as_second());
        data["last_tls_reload"] = active.last.clone();
    }

    pub async fn rotate(self: Arc<Self>, preview: bool, expected: Option<String>) -> Result<Value> {
        // A timed-out read holds the permit but can never publish a late result.
        let permit = Arc::new(self.writer.clone().try_acquire_owned()
            .context("another TLS reload is in progress")?);
        let started = jiff::Timestamp::now().as_millisecond();
        let guarded = expected.is_some();
        let status = |phase: &str, revision: u64, finished: Option<i64>| json!({
            "phase":phase, "revision":revision, "guarded":guarded, "started_at_unix_ms":started,
            "finished_at_unix_ms":finished, "retired_sessions":0,
        });
        if !preview {
            let mut active = self.active.write().unwrap();
            active.last = status("validating", active.revision, None);
        }
        let source = self.clone();
        let held = permit.clone();
        let read = tokio::task::spawn_blocking(move || {
            let _held = held;
            source.issuer.verify(&source.cert, &source.key)
        });
        let candidate = tokio::time::timeout(Duration::from_secs(5), read).await;
        let mut active = self.active.write().unwrap();
        let result = (|| -> Result<Value> {
            let next = candidate.context("TLS validation timed out, identity unchanged")?
                .context("TLS validation task failed")?
                .context("invalid gateway TLS certificate, key or issuer")?;
            ensure!(active.identity.names == next.names, "replacement must match the active gateway DNS and IP names");
            let digest = Sha256::new().chain_update(b"rfrp/frp-tls/v1")
                .chain_update(self.instance).chain_update(active.revision.to_be_bytes())
                .chain_update(next.chain_hash).finalize();
            let id = format!("{digest:x}");
            ensure!(expected.as_ref().is_none_or(|value| value == &id),
                    "TLS preview changed, run 'rfrps reload tls --dry-run' again");
            let changed = active.identity.chain_hash != next.chain_hash;
            let now = jiff::Timestamp::now().as_second();
            let mut data = json!({
                "scope":"frp-transport", "changed":changed, "chainChanged":changed, "reconnect":false,
                "previousSha256":active.identity.certificate.snapshot(now)["sha256"],
                "certificate":next.certificate.snapshot(now), "clientCaCount":self.clients,
                "addedClientCAs":[], "removedClientCAs":[], "retiredSessions":0,
            });
            if preview {
                data["dryRun"] = true.into();
                data["previewId"] = id.into();
            } else {
                if changed {
                    active.revision = active.revision.checked_add(1).context("TLS revision overflow")?;
                    active.identity = next;
                }
                if guarded { data["appliedPreviewId"] = id.into(); }
            }
            data["revision"] = active.revision.into();
            Ok(data)
        })();
        if !preview {
            let phase = if result.is_ok() { "applied" } else { "rejected" };
            active.last = status(phase, active.revision, Some(jiff::Timestamp::now().as_millisecond()));
            let revision = active.revision;
            drop(active);
            match &result {
                Ok(data) => self.log.info(format_args!("frp TLS revision={revision} changed={} guarded={guarded}", data["changed"])),
                Err(_) => self.log.warn(format_args!("frp TLS reload rejected revision={revision} guarded={guarded}")),
            }
        }
        result
    }
}

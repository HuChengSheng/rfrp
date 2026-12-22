//! Opt-in TLS termination for registered HTTP origins. The HTTPS route table
//! and the frp control listener never use this identity.
use anyhow::{ensure, Context, Result};
use rfrp_native::tls::{listener_identity, Certificate};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::PathBuf, sync::{Arc, RwLock}, time::Duration};
use tokio::sync::Semaphore;
use tokio_rustls::{rustls, TlsAcceptor};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    pub port: u16,
    pub server_names: Vec<String>,
    cert_file: PathBuf,
    key_file: PathBuf,
    #[serde(skip)]
    pub identity: Option<Arc<Listener>>,
}

impl Settings {
    pub fn prepare(&mut self) -> Result<()> {
        ensure!(self.port != 0, "port must be nonzero");
        ensure!((1..=64).contains(&self.server_names.len()), "expected 1 to 64 DNS names");
        let mut names = BTreeSet::new();
        for name in &mut self.server_names {
            *name = super::domain(name)?;
            ensure!(name.parse::<std::net::IpAddr>().is_err() && names.insert(name.clone()),
                    "expected distinct DNS names");
        }
        let source = Source {
            cert: self.cert_file.clone(), key: self.key_file.clone(), names: self.server_names.clone(),
        };
        let identity = source.load()?;
        self.identity = Some(Arc::new(Listener {
            source, instance: rand::random(), writer: Arc::new(Semaphore::new(1)),
            active: RwLock::new(Active { identity, revision: 1, last: Value::Null }),
        }));
        Ok(())
    }

    pub fn summary(&self) -> Value {
        json!({"port": self.port, "serverNames": self.server_names})
    }
}

struct Source {
    cert: PathBuf,
    key: PathBuf,
    names: Vec<String>,
}

struct Identity {
    acceptor: TlsAcceptor,
    certificate: Certificate,
    chain_hash: [u8; 32],
}

impl Source {
    fn load(&self) -> Result<Identity> {
        let (chain, key) = listener_identity(&self.cert, &self.key)?;
        let mut hash = Sha256::new();
        for item in &chain {
            hash.update((item.len() as u64).to_be_bytes());
            hash.update(item.as_ref());
        }
        let certificate = Certificate::from_chain(&chain, false)?;
        let now = jiff::Timestamp::now().as_second();
        ensure!(certificate.validity_period().is_some_and(|(start, end)| (start..=end).contains(&now)),
                "visitor certificate outside validity period");
        let builder = rustls::ServerConfig::builder();
        let certified = rustls::sign::CertifiedKey::from_der(chain, key, builder.crypto_provider())?;
        let mut resolver = rustls::server::ResolvesServerCertUsingSni::new();
        for name in &self.names {
            // rustls also checks each configured name against the leaf SAN.
            resolver.add(name, certified.clone()).context("invalid name or visitor certificate")?;
        }
        let mut tls = builder.with_no_client_auth().with_cert_resolver(Arc::new(resolver));
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Identity {
            acceptor: TlsAcceptor::from(Arc::new(tls)), certificate, chain_hash: hash.finalize().into(),
        })
    }
}

struct Active {
    identity: Identity,
    revision: u64,
    last: Value,
}

pub(crate) struct Listener {
    source: Source,
    active: RwLock<Active>,
    writer: Arc<Semaphore>,
    instance: [u8; 32],
}

impl Listener {
    // A handshake takes a snapshot. A new ServerConfig also gives the new
    // identity its own resumption cache, while established streams continue.
    pub fn acceptor(&self) -> TlsAcceptor {
        self.active.read().unwrap().identity.acceptor.clone()
    }

    pub fn certificate(&self) -> Certificate {
        self.active.read().unwrap().identity.certificate
    }

    pub fn add_info(&self, data: &mut Value) {
        let active = self.active.read().unwrap();
        data["config"]["vhostTlsRevision"] = active.revision.into();
        data["last_vhost_reload"] = active.last.clone();
        data["certificates"]["vhost"] = active.identity.certificate.snapshot(jiff::Timestamp::now().as_second());
    }

    pub async fn rotate(self: Arc<Self>, preview: bool, expected: Option<String>) -> Result<Value> {
        let permit = Arc::new(self.writer.clone().try_acquire_owned()
            .context("another vhost reload is in progress")?);
        let started = jiff::Timestamp::now().as_millisecond();
        let status = |phase: &str, revision: u64, finished: Option<i64>| json!({
            "phase":phase, "revision":revision, "guarded":expected.is_some(),
            "started_at_unix_ms":started, "finished_at_unix_ms":finished,
        });
        if !preview {
            let mut active = self.active.write().unwrap();
            active.last = status("validating", active.revision, None);
        }
        // No file I/O on the executor or under the handshake lock. A timed
        // out reader can never publish and holds its permit until it exits.
        let source = self.clone();
        let held = permit.clone();
        let read = tokio::task::spawn_blocking(move || {
            let _held = held;
            source.source.load()
        });
        let candidate = tokio::time::timeout(Duration::from_secs(5), read).await;
        let mut active = self.active.write().unwrap();
        let result = (|| -> Result<Value> {
            let next = candidate.context("vhost validation timed out")?
                .context("vhost validation task failed")?
                .context("invalid vhost certificate, key, validity or configured names")?;
            let digest = Sha256::new().chain_update(b"rfrp/vhost-tls/v1")
                .chain_update(self.instance).chain_update(active.revision.to_be_bytes())
                .chain_update(next.chain_hash).finalize();
            let id = format!("{digest:x}");
            ensure!(expected.as_ref().is_none_or(|value| value == &id),
                    "vhost preview changed, run 'rfrps reload vhost --dry-run' again");
            let changed = active.identity.chain_hash != next.chain_hash;
            let now = jiff::Timestamp::now().as_second();
            let mut data = json!({
                "scope":"vhost", "changed":changed,
                "previousSha256":active.identity.certificate.snapshot(now)["sha256"],
                "certificate":next.certificate.snapshot(now), "serverNames":self.source.names,
            });
            if preview {
                data["dryRun"] = true.into();
                data["previewId"] = id.into();
            } else {
                if changed {
                    active.revision = active.revision.checked_add(1).context("vhost revision overflow")?;
                    active.identity = next;
                }
                if expected.is_some() { data["appliedPreviewId"] = id.into(); }
            }
            data["revision"] = active.revision.into();
            Ok(data)
        })();
        if !preview {
            let phase = if result.is_ok() { "applied" } else { "rejected" };
            active.last = status(phase, active.revision, Some(jiff::Timestamp::now().as_millisecond()));
        }
        result
    }
}

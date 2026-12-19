//! Build the complete visitor TLS table before publishing it. A handshake
//! holds only its cloned acceptor. Route edits share the certificate writer.
use super::{Mode, Rule};
use crate::tls::{self, Certificate};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::sync::Semaphore;
use tokio_rustls::{
    rustls::{self, sign::CertifiedKey},
    TlsAcceptor,
};

// CONNECT routes describe destinations. They share one proxy identity per
// port and do not use the destination hostname to select the certificate.
type Site = (u16, Option<String>);
type Files = (PathBuf, PathBuf);
type Sources = BTreeMap<Site, Files>;

struct Identity {
    key: Arc<CertifiedKey>,
    leaf: Certificate,
    digest: [u8; 32],
}

impl Identity {
    fn load(files: &Files) -> Result<Self> {
        let (chain, key) = tls::listener_identity(&files.0, &files.1)
            .map_err(|_| anyhow::anyhow!("cannot read a complete PEM chain and one private key"))?;
        let mut previous: Option<x509_parser::certificate::X509Certificate<'_>> = None;
        for (index, der) in chain.iter().enumerate() {
            let (rest, parsed) = x509_parser::parse_x509_certificate(der).map_err(|_| {
                anyhow::anyhow!("invalid certificate at chain position {}", index + 1)
            })?;
            ensure!(
                rest.is_empty() && parsed.validity().is_valid(),
                "invalid or expired certificate at chain position {}",
                index + 1
            );
            if index == 0 {
                ensure!(
                    parsed
                        .extended_key_usage()?
                        .is_none_or(|usage| usage.value.server_auth || usage.value.any),
                    "certificate is not valid for TLS server authentication"
                );
            } else {
                ensure!(
                    parsed.basic_constraints()?.is_some_and(|c| c.value.ca)
                        && parsed.key_usage()?.is_none_or(|k| k.value.key_cert_sign()),
                    "certificate at chain position {} cannot sign certificates",
                    index + 1
                );
            }
            if let Some(child) = previous.take() {
                ensure!(
                    child.issuer() == parsed.subject()
                        && child.verify_signature(Some(parsed.public_key())).is_ok(),
                    "invalid certificate chain order or signature at position {}",
                    index + 1
                );
            }
            previous = Some(parsed);
        }
        let leaf = Certificate::from_chain(&chain, false)?;
        let digest = tls::chain_digest(&chain);
        let key = CertifiedKey::from_der(
            chain,
            key,
            rustls::ServerConfig::builder().crypto_provider(),
        )
        .context("invalid certificate or mismatched private key")?;
        key.keys_match()
            .context("private key does not match certificate")?;
        Ok(Self {
            key: Arc::new(key),
            leaf,
            digest,
        })
    }
}

struct Table {
    acceptors: HashMap<u16, TlsAcceptor>,
    sites: BTreeMap<Site, Arc<Identity>>,
    proxy_names: BTreeMap<u16, BTreeSet<String>>,
}

impl Table {
    fn load(files: &Sources, mut cache: HashMap<Files, Arc<Identity>>) -> Result<Self> {
        let mut sites = BTreeMap::new();
        let mut proxy_names = BTreeMap::new();
        let mut acceptors = HashMap::new();
        let mut resolvers = BTreeMap::new();
        for (site @ (port, host), pair) in files {
            let identity = match cache.entry(pair.clone()) {
                std::collections::hash_map::Entry::Occupied(v) => Arc::clone(v.get()),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let loaded = Identity::load(pair).map_err(|e| {
                        anyhow::anyhow!(
                            "TLS on port {port} ({}): {e}",
                            host.as_deref().unwrap_or("TCPMUX")
                        )
                    })?;
                    v.insert(Arc::new(loaded)).clone()
                }
            };
            if let Some(name) = host {
                let resolver = resolvers
                    .entry(*port)
                    .or_insert_with(rustls::server::ResolvesServerCertUsingSni::new);
                resolver
                    .add(name, (*identity.key).clone())
                    .with_context(|| {
                        format!("certificate does not cover HTTPS host {name} on port {port}")
                    })?;
            } else {
                let names = tls::names(&identity.key.cert[0])?;
                ensure!(
                    !names.is_empty(),
                    "TCPMUX certificate on port {port} needs a DNS or IP subject alternative name"
                );
                proxy_names.insert(*port, names);
                let resolver = rustls::sign::SingleCertAndKey::from(identity.key.clone());
                acceptors.insert(*port, acceptor(Arc::new(resolver), false));
            }
            sites.insert(site.clone(), identity);
        }
        for (port, resolver) in resolvers {
            acceptors.insert(port, acceptor(Arc::new(resolver), true));
        }
        Ok(Self {
            acceptors,
            sites,
            proxy_names,
        })
    }

    fn rows(&self, old: Option<&Self>) -> Vec<Value> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        self.sites
            .iter()
            .filter_map(|(site @ (port, host), identity)| {
                let mut row = identity.leaf.snapshot(now);
                if let Some(previous) = old {
                    let before = &previous.sites[site];
                    if before.digest == identity.digest {
                        return None;
                    }
                    row["previousSha256"] = hex::encode(before.leaf.fingerprint()).into();
                    row["previousChainSha256"] = hex::encode(before.digest).into();
                }
                row["port"] = (*port).into();
                row["host"] = json!(host);
                row["type"] = if host.is_some() { "https" } else { "tcpmux" }.into();
                row["chainSha256"] = hex::encode(identity.digest).into();
                Some(row)
            })
            .collect()
    }
}

fn acceptor(resolver: Arc<dyn rustls::server::ResolvesServerCert>, h2: bool) -> TlsAcceptor {
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    if h2 {
        config.alpn_protocols.push(b"h2".to_vec());
    }
    config.alpn_protocols.push(b"http/1.1".to_vec());
    TlsAcceptor::from(Arc::new(config))
}

struct Active {
    revision: u64,
    files: Arc<Sources>,
    table: Arc<Table>,
    last: Value,
}

struct Inner {
    proxy_names: BTreeMap<u16, BTreeSet<String>>,
    active: RwLock<Active>,
    writer: Arc<Semaphore>,
    preview_key: [u8; 32],
}

/// A host-owned handle for gateway HTTPS and secure TCPMUX certificates.
/// It cannot change the route table, tunnel identity or credential paths.
#[derive(Clone)]
pub struct SiteCertificates(Arc<Inner>);

pub(super) struct RouteEdit {
    _permit: tokio::sync::OwnedSemaphorePermit,
    next: Option<(u64, Arc<Sources>, Arc<Table>)>,
    pub revision: u64,
    pub digests: Vec<[u8; 32]>,
}

pub(super) struct Listener {
    set: SiteCertificates,
    port: u16,
}

impl Listener {
    pub(super) fn acceptor(&self) -> TlsAcceptor {
        self.set.0.active.read().unwrap().table.acceptors[&self.port].clone()
    }
}

impl SiteCertificates {
    pub(super) fn prepare_routes(&self, rules: &[Rule]) -> Result<RouteEdit> {
        let permit = self
            .0
            .writer
            .clone()
            .try_acquire_owned()
            .context("another vhost reload is in progress")?;
        let (revision, old, files) = {
            let active = self.0.active.read().unwrap();
            (active.revision, active.table.clone(), active.files.clone())
        };
        let sources = Self::sources(rules)?;
        let mut edit = RouteEdit {
            _permit: permit,
            next: None,
            revision,
            digests: Vec::new(),
        };
        if sources == *files {
            return Ok(edit);
        }
        for (key, pair) in &sources {
            if let Some(prior) = files.get(key).filter(|prior| *prior != pair) {
                let field = if prior.0 != pair.0 { "routes.cert_file" } else { "routes.key_file" };
                return Err(crate::config::reload::rejected(field,
                    &format!("Certificate paths for the existing site on port {} are fixed at startup", key.0),
                    "Replace the contents at the original paths and run 'rfrps reload vhost --dry-run', or restart rfrps to use new paths."));
            }
        }
        // Use the live identities even if a renewal tool has staged new files.
        let cache = files
            .iter()
            .map(|(site, pair)| (pair.clone(), old.sites[site].clone()))
            .collect();
        let table = Table::load(&sources, cache)?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        for (site, identity) in &table.sites {
            if !files.contains_key(site) {
                ensure!(
                    identity
                        .leaf
                        .validity_period()
                        .is_some_and(|(start, end)| (start..=end).contains(&now)),
                    "certificate for new site on port {} is outside its validity period",
                    site.0
                );
            }
        }
        edit.digests = table.sites.values().map(|s| s.digest).collect();
        edit.next = Some((
            revision.checked_add(1).context("vhost revision overflow")?,
            Arc::new(sources),
            Arc::new(table),
        ));
        Ok(edit)
    }

    // The caller holds the route write lock. Hold the TLS lock across the
    // route swap too so neither a handshake nor a lookup sees a partial edit.
    pub(super) fn publish_routes(&self, edit: RouteEdit, publish: impl FnOnce()) {
        if let Some((revision, files, table)) = edit.next {
            let mut active = self.0.active.write().unwrap();
            active.revision = revision;
            active.files = files;
            let old = std::mem::replace(&mut active.table, table);
            publish();
            drop(active);
            drop(old);
        } else {
            publish();
        }
    }

    fn sources(rules: &[Rule]) -> Result<Sources> {
        let mut files = BTreeMap::new();
        for rule in rules {
            let host = match rule.mode() {
                Mode::Terminate => Some(rule.host.clone()),
                Mode::SecureConnect => None,
                _ => continue,
            };
            let cert = rule.cert_file.as_ref().context("missing cert_file")?;
            let key = rule.key_file.as_ref().context("missing key_file")?;
            files.insert((rule.port, host), (cert.clone(), key.clone()));
        }
        Ok(files)
    }

    pub(super) fn new(rules: &[Rule]) -> Result<Option<Self>> {
        let files = Self::sources(rules)?;
        if files.is_empty() {
            return Ok(None);
        }
        let table = Arc::new(Table::load(&files, HashMap::new())?);
        Ok(Some(Self(Arc::new(Inner {
            proxy_names: table.proxy_names.clone(),
            active: RwLock::new(Active {
                revision: 1,
                files: Arc::new(files),
                table,
                last: Value::Null,
            }),
            writer: Arc::new(Semaphore::new(1)),
            preview_key: rand::random(),
        }))))
    }

    pub(super) fn listener(&self, port: u16) -> Option<Listener> {
        self.0
            .active
            .read()
            .unwrap()
            .table
            .acceptors
            .contains_key(&port)
            .then(|| Listener {
                set: self.clone(),
                port,
            })
    }

    /// Public metadata for the currently served generation. No file reads.
    pub fn snapshot(&self) -> Value {
        let (revision, table, last) = {
            let active = self.0.active.read().unwrap();
            (active.revision, active.table.clone(), active.last.clone())
        };
        json!({"revision":revision,"sites":table.rows(None),"lastReload":last})
    }

    /// Single role summary for the monitoring page, without site names or fingerprints.
    pub fn earliest(&self) -> Option<Certificate> {
        let table = self.0.active.read().unwrap().table.clone();
        table
            .sites
            .values()
            .map(|s| s.leaf)
            .min_by_key(|leaf| leaf.validity_period().map(|(_, end)| end))
    }

    /// Read and validate the entire configured set without changing it.
    pub async fn preview(&self) -> Result<Value> {
        self.rotate(true, None).await
    }

    /// Apply a reviewed set. The preview ID belongs to this gateway and revision.
    pub async fn apply(&self, preview_id: &str) -> Result<Value> {
        self.rotate(false, Some(preview_id)).await
    }

    /// Validate and apply in one operation.
    pub async fn reload(&self) -> Result<Value> {
        self.rotate(false, None).await
    }

    async fn rotate(&self, preview: bool, expected: Option<&str>) -> Result<Value> {
        let permit = Arc::new(
            self.0
                .writer
                .clone()
                .try_acquire_owned()
                .context("another vhost reload is in progress")?,
        );
        let (revision, old, files) = {
            let active = self.0.active.read().unwrap();
            (active.revision, active.table.clone(), active.files.clone())
        };
        // Keep the old acceptors alive through publication so their caches
        // are released only after the handshake lock is released.
        let previous = old.clone();
        let now_ms = || (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        let started = now_ms();
        let expected = expected.map(str::to_owned);
        let guarded = expected.is_some();
        let source = self.0.clone();
        let held = permit.clone();
        let reader = tokio::task::spawn_blocking(move || {
            let _held = held;
            let table = Table::load(&files, HashMap::new())?;
            for (port, names) in &source.proxy_names {
                ensure!(names.is_subset(&table.proxy_names[port]),"TCPMUX certificate on port {port} must retain the original proxy DNS and IP names");
            }
            let mut mac = Hmac::<Sha256>::new_from_slice(&source.preview_key).expect("HMAC key");
            mac.update(b"rfrp/native-sites/v1");
            mac.update(&revision.to_be_bytes());
            // Route edits that change the site set advance this revision too.
            for identity in table.sites.values() {
                mac.update(&identity.digest);
            }
            let id = hex::encode(mac.finalize().into_bytes());
            ensure!(
                expected.as_ref().is_none_or(|value| value == &id),
                "vhost preview changed. Run 'rfrps reload vhost --dry-run' again"
            );
            let changes = table.rows(Some(&previous));
            let changed = !changes.is_empty();
            let next = if changed && !preview {
                revision.checked_add(1).context("vhost revision overflow")?
            } else {
                revision
            };
            let mut data = json!({"scope":"sites","changed":changed,"changes":changes,
                                 "revision":next,"sites":table.sites.len()});
            if preview {
                data["dryRun"] = true.into();
                data["previewId"] = id.into();
            } else if guarded {
                data["appliedPreviewId"] = id.into();
            }
            let update = (next != revision).then(|| (next, Arc::new(table)));
            Ok::<_, anyhow::Error>((data, update))
        });
        // The worker never publishes. Cancellation or timeout therefore leaves
        // the current generation intact even if a filesystem read finishes late.
        let result = match tokio::time::timeout(Duration::from_secs(5), reader).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(anyhow::anyhow!("vhost validation task failed")),
            Err(_) => Err(anyhow::anyhow!(
                "vhost validation timed out. Active certificates unchanged"
            )),
        };
        if !preview {
            let mut active = self.0.active.write().unwrap();
            if let Ok((_, Some((revision, table)))) = &result {
                active.revision = *revision;
                active.table = table.clone();
            }
            active.last = json!({
                "phase":if result.is_ok() {"applied"} else {"rejected"},
                "revision":active.revision, "guarded":guarded,
                "started_at_unix_ms":started, "finished_at_unix_ms":now_ms(),
            });
        }
        drop(old);
        result.map(|(data, _)| data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guarded_site_updates_are_instance_scoped_and_single_writer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cert = dir.path().join("site.pem");
        let key = dir.path().join("key.pem");
        let issue = || -> Result<()> {
            let pair = rcgen::generate_simple_self_signed(vec!["app.test".to_string()])?;
            std::fs::write(&cert, pair.cert.pem())?;
            std::fs::write(&key, pair.key_pair.serialize_pem())?;
            Ok(())
        };
        issue()?;
        let rules: Vec<Rule> = serde_json::from_value(json!([{
            "type":"https","port":443,"host":"app.test","client":"studio","service":"site",
            "cert_file":cert,"key_file":key
        }]))?;
        let first = SiteCertificates::new(&rules)?.unwrap();
        let second = SiteCertificates::new(&rules)?.unwrap();
        let original = first.snapshot();
        let held = first.0.writer.try_acquire().unwrap();
        assert!(first.preview().await.is_err());
        drop(held);
        issue()?;
        let preview = first.preview().await?;
        let id = preview["previewId"].as_str().unwrap();
        assert_eq!(first.snapshot()["revision"], 1);
        assert!(second.apply(id).await.is_err());
        assert_eq!(
            second.snapshot()["sites"][0]["sha256"],
            original["sites"][0]["sha256"]
        );
        assert_eq!(first.apply(id).await?["revision"], 2);
        assert!(first.apply(id).await.is_err());
        assert_eq!(first.reload().await?["revision"], 2);
        Ok(())
    }
}

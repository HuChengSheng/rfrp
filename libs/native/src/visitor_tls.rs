//! Native visitor identity. Each accepted handshake uses one validated snapshot.
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{fs::OpenOptions, io::Read, path::{Path, PathBuf}, sync::{Arc, RwLock}, time::Duration};
use tokio_rustls::{rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer}, TlsAcceptor};

struct Snapshot {
    acceptor: TlsAcceptor,
    fingerprint: String,
    file_digest: [u8; 32],
}

pub(crate) struct VisitorIdentity {
    cert: PathBuf,
    key: PathBuf,
    http2: Option<bool>,
    current: RwLock<Snapshot>,
}

fn pem(path: &Path) -> Result<Vec<u8>> {
    const LIMIT: usize = 4 * 1024 * 1024;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(path).map_err(|err| rfrp_config::discovery::read_error(path, err))?;
    ensure!(file.metadata()?.is_file(), "visitor PEM must be a regular file");
    let mut bytes = Vec::new();
    file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "visitor PEM exceeds 4 MiB");
    Ok(bytes)
}

fn read_pair(cert: &Path, key: &Path, http2: Option<bool>, active: Option<[u8; 32]>) -> Result<Option<Snapshot>> {
    let cert = pem(cert).context("read visitor certificate")?;
    let key = pem(key).context("read visitor private key")?;
    let file_digest = Sha256::new().chain_update((cert.len() as u64).to_be_bytes())
        .chain_update(&cert).chain_update(&key).finalize().into();
    if active == Some(file_digest) { return Ok(None); }
    let chain = CertificateDer::pem_slice_iter(&cert).collect::<Result<Vec<_>,_>>().context("invalid visitor PEM chain")?;
    let key = PrivateKeyDer::from_pem_slice(&key).context("invalid visitor PEM private key")?;
    let (acceptor, fingerprint) = crate::tls::visitor_acceptor(chain, key, http2)?;
    Ok(Some(Snapshot { acceptor, fingerprint, file_digest }))
}

impl VisitorIdentity {
    pub(crate) fn load(cert: PathBuf, key: PathBuf, http2: Option<bool>) -> Result<Self> {
        let initial = read_pair(&cert, &key, http2, None)?.context("missing visitor identity")?;
        Ok(Self { cert, key, http2, current: RwLock::new(initial) })
    }

    pub(crate) fn acceptor(&self) -> TlsAcceptor { self.current.read().unwrap().acceptor.clone() }
    pub(crate) fn fingerprint(&self) -> String { self.current.read().unwrap().fingerprint.clone() }
    pub(crate) fn digest(&self) -> [u8;32] { self.current.read().unwrap().file_digest }

    pub(crate) async fn watch(self: Arc<Self>, name: String, logger: crate::diagnostics::Logger) {
        use crate::diagnostics::Fields;
        let mut last_error = None;
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let identity = self.clone();
            let read = tokio::task::spawn_blocking(move || {
                let active = identity.current.read().unwrap().file_digest;
                read_pair(&identity.cert, &identity.key, identity.http2, Some(active))
            }).await;
            match read.context("visitor certificate reader stopped").and_then(|r| r) {
                Ok(replacement) => {
                    let changed = replacement.is_some();
                    if let Some(next) = replacement { *self.current.write().unwrap() = next; }
                    if last_error.take().is_some() || changed {
                        if logger.enabled() {
                            logger.info("visitor_certificate_loaded", Fields { proxy: Some(&name), ..Fields::default() });
                        } else {
                            eprintln!("[{name}] active visitor certificate SHA-256 {}", self.fingerprint());
                        }
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    if last_error.as_ref() != Some(&message) {
                        if logger.enabled() {
                            logger.warn("visitor_certificate_failed", Fields {
                                proxy: Some(&name), ..Fields::code("retained_previous")
                            });
                        } else {
                            eprintln!("[{name}] visitor certificate refresh failed: {message}; retaining SHA-256 {}", self.fingerprint());
                        }
                        last_error = Some(message);
                    }
                }
            }
        }
    }
}

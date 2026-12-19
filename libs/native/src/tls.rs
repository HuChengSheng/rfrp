//! TLS 1.3 with mutual certificate authentication for native control and work channels.
pub(crate) mod auth;
pub mod forward;
mod certificate;
pub use certificate::Certificate;
use std::path::Path;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use tokio_rustls::rustls::{
    self,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
    RootCertStore,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::config::TlsFiles;

pub const ALPN: &[u8] = b"rfrp/1";

// A credential may be replaced while an agent is offline. Bound each read
// and reject non-regular sources even if a rotation left a FIFO at the path.
pub(crate) fn identity_pem(path: &Path) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    use std::io::Read;
    const LIMIT: usize = 4 * 1024 * 1024;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(path).map_err(|err| rfrp_config::discovery::read_error(path, err))?;
    ensure!(file.metadata()?.is_file(), "identity PEM must be a regular file");
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    file.take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "identity PEM exceeds 4 MiB");
    Ok(bytes)
}

pub fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let chain = CertificateDer::pem_file_iter(path)
        .with_context(|| format!("open PEM certificate file {}", path.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(
        !chain.is_empty(),
        "empty PEM certificate file {}",
        path.display()
    );
    Ok(chain)
}

pub fn private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(path).with_context(|| format!("read PEM private key {}", path.display()))
}

pub fn trust_roots(ca_file: &Path) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in certificates(ca_file)? {
        roots.add(cert).context("invalid trust anchor")?;
    }
    Ok(roots)
}

fn system_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    roots
}

pub fn forward_proxy_trust() -> rustls::ClientConfig {
    rustls::ClientConfig::builder().with_root_certificates(system_roots()).with_no_client_auth()
}

pub fn https_backend(ca_file: Option<&Path>) -> Result<rustls::ClientConfig> {
    Ok(backend_with_identity(ca_file)?.0)
}

pub(crate) fn backend_with_identity(ca_file: Option<&Path>) -> Result<(rustls::ClientConfig, Option<[u8;32]>)> {
    let (roots, identity) = match ca_file {
        // A reload can encounter a partial deployment. Validate the entire
        // bounded PEM bundle before replacing the active backend trust.
        Some(path) => {
            let (roots, ids) = rotation::roots(path, true).context("loading HTTPS backend CA")?;
            let mut digest = Sha256::new();
            for id in ids { digest.update(id); }
            (roots, Some(digest.finalize().into()))
        }
        None => (system_roots(), None),
    };
    ensure!(!roots.is_empty(), "no trusted HTTPS backend CA certificates available");
    Ok((rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth(), identity))
}

pub fn server(files: &TlsFiles) -> Result<TlsAcceptor> {
    Ok(ServerIdentity::load(files, None, false)?.acceptor)
}

mod rotation;
pub use rotation::{GatewayIssuer, VerifiedGatewayKey};
pub(crate) use rotation::{chain_digest, names, rotation_roots, ServerIdentity};

pub(crate) fn renewal_chain(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    rotation::chain(path, true)
}

// A public account file identifies one leaf. Client CA trust and proof of
// key ownership are checked by rustls on the live connection.
pub(crate) fn account_fingerprint(path: &Path) -> Result<[u8;32]> {
    let chain = rotation::chain(path, true).context("expected a PEM client certificate without a private key")?;
    ensure!(chain.len() == 1, "supply exactly one client leaf certificate");
    check_client_leaf(&chain[0])?;
    Ok(Sha256::digest(&chain[0]).into())
}

fn check_client_leaf(der: &CertificateDer<'_>) -> Result<()> {
    let (rest, cert) = x509_parser::parse_x509_certificate(der.as_ref()).ok()
        .context("invalid client leaf certificate")?;
    ensure!(rest.is_empty() && cert.validity().is_valid(), "invalid or expired client certificate");
    ensure!(cert.basic_constraints()?.is_none_or(|b| !b.value.ca)
            && cert.key_usage()?.is_none_or(|k| k.value.digital_signature() && !k.value.key_cert_sign())
            && cert.extended_key_usage()?.is_none_or(|e| e.value.client_auth || e.value.any),
            "expected a client authentication leaf with digital signature usage, not a CA or server certificate");
    Ok(())
}

/// Read a dedicated listener identity with bounded, regular-file semantics.
pub fn listener_identity(cert: &Path, key: &Path)
    -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let chain = rotation::chain(cert, true)?;
    Ok((chain, rotation::key(key, true)?))
}

pub fn visitor_acceptor(chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>,
                        http2: Option<bool>) -> Result<(TlsAcceptor, String)> {
    let fingerprint = format!("{:x}", Sha256::digest(chain.first().context("missing visitor certificate")?.as_ref()));
    let mut config = rustls::ServerConfig::builder().with_no_client_auth()
        .with_single_cert(chain, key).context("invalid visitor certificate or key")?;
    if let Some(h2) = http2 {
        if h2 { config.alpn_protocols.push(b"h2".to_vec()); }
        config.alpn_protocols.push(b"http/1.1".to_vec());
    }
    Ok((TlsAcceptor::from(Arc::new(config)), fingerprint))
}

pub fn client(files: &TlsFiles) -> Result<TlsConnector> {
    Ok(client_identity(files, trust_roots(&files.ca_file)?)?.0)
}

pub(crate) fn client_identity(files: &TlsFiles, roots: RootCertStore) -> Result<(TlsConnector, Certificate)> {
    let (chain, key) = device_pair(files)?;
    let certificate = Certificate::from_chain(&chain, false)?;
    Ok((device_connector(chain, key, roots)?, certificate))
}

fn device_pair(files: &TlsFiles) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let pem = identity_pem(&files.cert_file).context("read device certificate")?;
    let chain = CertificateDer::pem_slice_iter(&pem).collect::<Result<Vec<_>, _>>()
        .context("invalid device certificate chain")?;
    let key = identity_pem(&files.key_file).context("read device private key")?;
    let key = PrivateKeyDer::from_pem_slice(&key).context("invalid device private key")?;
    Ok((chain, key))
}

fn device_connector(chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>,
                    roots: RootCertStore) -> Result<TlsConnector> {
    let mut config =
        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)?;
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.resumption = rustls::client::Resumption::disabled();
    Ok(TlsConnector::from(Arc::new(config)))
}

// Offline preflight for deployments using the native enrollment CA on
// both sides. Independently issued client chains can use a separate CA.
pub(crate) fn check_device(files: &TlsFiles, issuer: Option<&Path>) -> Result<Certificate> {
    let roots = trust_roots(&files.ca_file)?;
    let issuer = match issuer {
        Some(path) => trust_roots(path)?,
        None => roots.clone(),
    };
    let (chain, key) = device_pair(files)?;
    let certificate = Certificate::from_chain(&chain, false)?;
    let (leaf, intermediates) = chain.split_first().context("missing device certificate")?;
    WebPkiClientVerifier::builder(Arc::new(issuer)).build()?
        .verify_client_cert(leaf, intermediates, rustls::pki_types::UnixTime::now())
        .context("device certificate chain, client usage or validity check failed")?;
    device_connector(chain, key, roots).context("device certificate and private key must match")?;
    Ok(certificate)
}

pub fn check_client_alpn(conn: &rustls::ClientConnection) -> Result<()> {
    ensure!(
        conn.alpn_protocol() == Some(ALPN),
        "gateway did not negotiate rfrp/1"
    );
    Ok(())
}

pub fn peer_fingerprint(conn: &rustls::ServerConnection) -> Result<String> {
    ensure!(
        conn.alpn_protocol() == Some(ALPN),
        "agent did not negotiate rfrp/1"
    );
    let leaf = conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .context("authenticated client certificate required")?;
    Ok(format!("{:x}", Sha256::digest(leaf.as_ref())))
}

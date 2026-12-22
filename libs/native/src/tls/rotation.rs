//! Read each file once. The acceptor, public diagnostics and preview digest
//! must all describe the same bytes even when deployment replaces a file.
use super::*;
use crate::config::{Field, Hint, Protocol};
use rustls::pki_types::UnixTime;
use std::collections::BTreeSet;
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

pub(crate) struct ServerIdentity {
    pub acceptor: TlsAcceptor,
    pub(crate) required: Option<TlsAcceptor>,
    pub certificate: Certificate,
    pub roots: BTreeSet<[u8; 32]>,
    pub issuers: BTreeSet<[u8; 32]>,
    pub chain_hash: [u8; 32],
    pub names: BTreeSet<String>,
}

// Do not silently drop a partially written block in a multi-root bundle.
// A missing root is an explicit request to retire all current sessions.
fn check_bundle(pem: &[u8]) -> Result<usize> {
    let mut inside = false;
    let mut blocks = 0;
    for line in pem.split(|b| *b == b'\n').map(<[u8]>::trim_ascii) {
        match line {
            b"-----BEGIN CERTIFICATE-----" if !inside => inside = true,
            b"-----END CERTIFICATE-----" if inside => {
                inside = false;
                blocks += 1;
                ensure!(blocks <= 256, "too many certificate blocks");
            }
            _ if line.is_empty() || (!inside && line.starts_with(b"#")) => {}
            _ if inside && !line.starts_with(b"-") => {}
            _ => anyhow::bail!("unexpected data in certificate bundle"),
        }
    }
    ensure!(!inside && blocks > 0, "incomplete certificate bundle");
    Ok(blocks)
}

pub(super) fn chain(path: &Path, strict: bool) -> Result<Vec<CertificateDer<'static>>> {
    let pem = identity_pem(path)?;
    let count = if strict { Some(check_bundle(&pem)?) } else { None };
    let certs = CertificateDer::pem_slice_iter(&pem).take(257).collect::<Result<Vec<_>, _>>()?;
    ensure!(!certs.is_empty() && certs.len() <= 256, "expected 1 to 256 PEM certificates");
    ensure!(count.is_none_or(|n| n == certs.len()), "incomplete PEM decoding");
    Ok(certs)
}

pub(super) fn key(path: &Path, strict: bool) -> Result<PrivateKeyDer<'static>> {
    let pem = identity_pem(path)?;
    if strict {
        let labels = pem.split(|b| *b == b'\n').map(<[u8]>::trim_ascii)
            .filter(|line| line.starts_with(b"-----BEGIN ")).count();
        ensure!(labels == 1 && pem.trim_ascii_end().ends_with(b"PRIVATE KEY-----"),
                "expected exactly one gateway private key");
    }
    PrivateKeyDer::from_pem_slice(&pem).context("invalid gateway private key")
}

pub(super) fn roots(path: &Path, strict: bool) -> Result<(RootCertStore, BTreeSet<[u8; 32]>)> {
    let mut store = RootCertStore::empty();
    let mut ids = BTreeSet::new();
    for der in chain(path, strict)? {
        if strict {
            let (rest, ca) = parse_x509_certificate(&der).ok().context("invalid CA")?;
            ensure!(rest.is_empty() && ca.validity().is_valid()
                && ca.basic_constraints()?.is_some_and(|b| b.value.ca)
                && ca.key_usage()?.is_none_or(|k| k.value.key_cert_sign()),
                "invalid CA role or validity");
        }
        if ids.insert(Sha256::digest(&der).into()) {
            store.add(der)?;
        }
    }
    Ok((store, ids))
}

pub(crate) fn rotation_roots(path: &Path) -> Result<RootCertStore> {
    Ok(roots(path, true)?.0)
}

pub(crate) fn names(leaf: &CertificateDer<'_>) -> Result<BTreeSet<String>> {
    let (rest, cert) = parse_x509_certificate(leaf).ok().context("invalid TLS leaf")?;
    ensure!(rest.is_empty(), "invalid TLS leaf encoding");
    let mut names = BTreeSet::new();
    if let Some(alt) = cert.subject_alternative_name()? {
        for name in &alt.value.general_names {
            match name {
                GeneralName::DNSName(dns) => { names.insert(format!("dns/{}", dns.to_ascii_lowercase())); }
                GeneralName::IPAddress(ip) => { names.insert(format!("ip/{}", hex::encode(ip))); }
                _ => {}
            }
        }
    }
    Ok(names)
}

/// Trust for verifying the gateway's own certificate, independent of the
/// client verifier. Keep the startup anchors fixed across leaf renewals.
pub struct GatewayIssuer(RootCertStore);

pub struct VerifiedGatewayKey {
    pub key: Arc<rustls::sign::CertifiedKey>,
    pub certificate: Certificate,
    pub names: BTreeSet<String>,
    pub chain_hash: [u8; 32],
}

pub(crate) fn chain_digest(chain: &[CertificateDer<'_>]) -> [u8; 32] {
    let mut digest = Sha256::new();
    for item in chain {
        digest.update((item.len() as u64).to_be_bytes());
        digest.update(item.as_ref());
    }
    digest.finalize().into()
}

impl GatewayIssuer {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(Self(rotation_roots(path)?))
    }

    pub fn verify(&self, cert_path: &Path, key_path: &Path) -> Result<VerifiedGatewayKey> {
        let (chain, key) = listener_identity(cert_path, key_path)?;
        let certificate = Certificate::from_chain(&chain, false)?;
        let names = names(&chain[0])?;
        ensure!(!names.is_empty(), "gateway TLS certificate needs DNS or IP subject alternative names");
        let builder = rustls::ServerConfig::builder();
        let provider = builder.crypto_provider();
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &rustls::server::ParsedCertificate::try_from(&chain[0])?,
            &self.0, &chain[1..], UnixTime::now(), provider.signature_verification_algorithms.all,
        ).context("gateway certificate issuer, validity or server usage check failed")?;
        let chain_hash = chain_digest(&chain);
        let key = rustls::sign::CertifiedKey::from_der(chain, key, provider)?;
        key.keys_match().context("gateway certificate does not match the private key")?;
        Ok(VerifiedGatewayKey { key: Arc::new(key), certificate, names, chain_hash })
    }
}

impl ServerIdentity {
    pub(crate) fn load(files: &TlsFiles, issuer: Option<&Path>, reload: bool) -> Result<Self> {
        Self::build(files, issuer, reload, None)
    }

    pub(crate) fn load_accounts(files: &TlsFiles, issuer: Option<&Path>, reload: bool, protocol: Protocol) -> Result<Self> {
        Self::build(files, issuer, reload, Some(protocol))
    }

    fn build(files: &TlsFiles, issuer: Option<&Path>, reload: bool, account_protocol: Option<Protocol>) -> Result<Self> {
        let accounts = account_protocol.is_some();
        let strict = accounts || reload;
        let (anchors, client_roots) = if accounts && files.ca_file.as_os_str().is_empty() {
            ensure!(!reload || issuer.is_some(),
                "set gateway_ca_file before starting rfrps to verify gateway TLS rotation");
            (RootCertStore::empty(), BTreeSet::new())
        } else {
            roots(&files.ca_file, strict)
                .context(Hint("check the complete PEM client CA bundle, CA usage and validity dates"))
                .context(Field("tls.ca_file".into()))?
        };
        let issuer = issuer.map(|path| roots(path, true)).transpose()
            .context(Hint("check the gateway issuer CA bundle and its validity dates"))
            .context(Field("gateway_ca_file".into()))?;
        let chain = chain(&files.cert_file, strict || issuer.is_some())
            .context(Hint("supply a complete PEM certificate chain with the gateway certificate first"))
            .context(Field("tls.cert_file".into()))?;
        let certificate = Certificate::from_chain(&chain, false)
            .context(Hint("check the gateway certificate encoding, usage and validity dates"))
            .context(Field("tls.cert_file".into()))?;
        if accounts {
            let now = time::OffsetDateTime::now_utc().unix_timestamp();
            if !certificate.validity_period().is_some_and(|(a,b)| (a..b).contains(&now)) {
                return Err(crate::config::invalid("tls.cert_file",
                    "gateway certificate outside validity period. Check the clock and certificate dates"));
            }
        }
        let names = names(&chain[0]).context(Hint("check the gateway certificate subject alternative names"))
            .context(Field("tls.cert_file".into()))?;
        let builder = rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13]);
        if reload || issuer.is_some() {
            if names.is_empty() {
                return Err(crate::config::invalid("tls.cert_file",
                    "gateway TLS certificate needs DNS or IP subject alternative names"));
            }
            let leaf = rustls::server::ParsedCertificate::try_from(&chain[0])
                .context(Hint("invalid gateway certificate encoding"))
                .context(Field("tls.cert_file".into()))?;
            rustls::client::verify_server_cert_signed_by_trust_anchor(
                &leaf, issuer.as_ref().map_or(&anchors, |pair| &pair.0), &chain[1..], UnixTime::now(),
                builder.crypto_provider().signature_verification_algorithms.all,
            ).context(Hint("gateway certificate issuer, validity or server usage check failed. Check the chain and configured issuer CA"))
                .context(Field("tls.cert_file".into()))?;
        }
        let chain_hash = chain_digest(&chain);
        let key = key(&files.key_file, strict)
            .context(Hint("supply one readable PEM private key matching tls.cert_file"))
            .context(Field("tls.key_file".into()))?;
        let key_error = || crate::config::invalid("tls.key_file",
            "cannot load the gateway key pair. Check the key format and that it matches tls.cert_file");
        // A configured client CA also permits switching to mTLS on user reload.
        let resume_work = account_protocol == Some(Protocol::Tcp) && client_roots.is_empty();
        let accept = |cfg| gateway_acceptor(cfg, if accounts { auth::FILE } else { ALPN }, resume_work);
        // Construct both account policies from a single validated snapshot.
        // Changing users can switch the policy without reading TLS files.
        let (acceptor, required) = if client_roots.is_empty() {
            (accept(builder.with_no_client_auth().with_single_cert(chain, key).map_err(|_| key_error())?), None)
        } else {
            let roots = Arc::new(anchors);
            let required = WebPkiClientVerifier::builder(roots.clone()).build()?;
            if accounts {
                let optional = WebPkiClientVerifier::builder(roots).allow_unauthenticated().build()?;
                let strict = builder.clone().with_client_cert_verifier(required)
                    .with_single_cert(chain.clone(), key.clone_key()).map_err(|_| key_error())?;
                let mixed = builder.with_client_cert_verifier(optional).with_single_cert(chain, key).map_err(|_| key_error())?;
                (accept(mixed), Some(accept(strict)))
            } else {
                (accept(builder.with_client_cert_verifier(required).with_single_cert(chain, key).map_err(|_| key_error())?), None)
            }
        };
        let issuers = issuer.map_or_else(|| client_roots.clone(), |pair| pair.1);
        Ok(Self { acceptor, required, certificate, roots:client_roots, issuers,
                  chain_hash, names })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_bundle_never_removes_a_trust_anchor() {
        let block = "-----BEGIN CERTIFICATE-----\r\nYQ==\r\n-----END CERTIFICATE-----\r\n";
        assert_eq!(check_bundle(format!("# root\n{block}{block}").as_bytes()).unwrap(), 2);
        for tail in ["-----BEGIN CERTIFICATE-----\nYQ==", "-----BEG", "-----END CERTIFICATE-----",
                     "-----BEGIN PRIVATE KEY-----", "unexpected text"] {
            assert!(check_bundle(format!("{block}{tail}").as_bytes()).is_err());
        }
        assert!(check_bundle(block.repeat(257).as_bytes()).is_err());
    }
}

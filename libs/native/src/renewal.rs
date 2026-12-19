//! The issuer stays offline. A previous fingerprint can retrieve one public
//! leaf but cannot claim a session, a listener, or a work connection.
use crate::config::TlsFiles;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use std::{io::Write, path::Path};
use x509_parser::{certificate::X509Certificate, parse_x509_certificate};

#[cfg(feature = "identity-cli")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Device {
    pub name: String,
    pub fingerprint: String,
    pub ports: Vec<u16>,
    #[serde(skip)]
    pub account: bool,
}

#[cfg(feature = "identity-cli")]
pub(super) fn read_grant(path: &Path) -> Result<Device> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Grants {
        #[serde(default)]
        grants: Vec<Device>,
        auth: Option<crate::token::Auth>,
    }
    let bytes = crate::tls::identity_pem(path).context("reading device grant")?;
    let text = std::str::from_utf8(&bytes).context("invalid grant encoding")?;
    let data: Grants = toml::from_str(text).map_err(|_| anyhow::anyhow!("invalid device grant file"))?;
    if let Some(auth) = data.auth {
        ensure!(data.grants.is_empty(), "supply one named mTLS account or one device grant");
        let (name, fingerprint, ports) = auth.certificate_grant(path)?;
        return Ok(Device { name, fingerprint: hex::encode(fingerprint), ports, account: true });
    }
    let [mut device]: [Device; 1] = data.grants.try_into()
        .map_err(|_| anyhow::anyhow!("expected exactly one device grant"))?;
    ensure!(!device.name.is_empty() && device.name.len() <= 128 && !device.name.chars().any(char::is_control),
            "invalid grant name");
    ensure!(!device.ports.contains(&0), "invalid device ports");
    device.ports.sort_unstable();
    device.ports.dedup();
    Ok(device)
}

pub(super) fn device<'a>(der: &'a [u8], name: Option<&str>) -> Result<X509Certificate<'a>> {
    let (rest, cert) = parse_x509_certificate(der).ok().context("invalid device leaf")?;
    let cn = cert.subject().iter_common_name().next().and_then(|cn| cn.as_str().ok())
        .context("missing device name")?;
    ensure!(rest.is_empty() && cert.subject().iter_attributes().count() == 1
            && name.is_none_or(|expected| expected == cn)
            && cert.basic_constraints()?.is_some_and(|v| !v.value.ca)
            && cert.key_usage()?.is_some_and(|u| u.value.digital_signature() && !u.value.key_cert_sign())
            && cert.extended_key_usage()?.is_some_and(|u| u.value.client_auth && !u.value.server_auth && !u.value.any)
            && cert.subject_alternative_name()?.is_none(), "unexpected device name or certificate usage");
    Ok(cert)
}

pub(super) fn verify_issuer(cert: &X509Certificate<'_>, ca: &[u8]) -> Result<()> {
    let (rest, issuer) = parse_x509_certificate(ca).ok().context("invalid enrollment CA")?;
    ensure!(rest.is_empty() && issuer.validity().is_valid() && issuer.subject() == cert.issuer()
            && issuer.basic_constraints()?.is_some_and(|b| b.value.ca)
            && issuer.key_usage()?.is_some_and(|k| k.value.key_cert_sign())
            && cert.validity().is_valid() && cert.validity().not_after <= issuer.validity().not_after,
            "invalid device certificate issuer or validity");
    cert.verify_signature(Some(issuer.public_key())).context("invalid device certificate signature")
}

fn decode(encoded: &str) -> Result<Vec<u8>> {
    ensure!(encoded.len() <= 8192, "device certificate delivery too large");
    Ok(STANDARD.decode(encoded).context("invalid renewal encoding")?)
}

fn check_pair(old: &X509Certificate<'_>, next: &X509Certificate<'_>) -> Result<()> {
    ensure!(old.subject() == next.subject() && old.issuer() == next.issuer()
            && old.public_key().raw == next.public_key().raw
            && next.validity().not_after > old.validity().not_after,
            "renewal must keep the device key, issuer and name and extend expiry");
    Ok(())
}

pub(crate) fn check_delivery(previous: &str, prev_id: &str, encoded: &str, fingerprint: &str,
                             name: &str, ca: &Path) -> Result<()> {
    let old_der = decode(previous)?;
    ensure!(hex::encode(Sha256::digest(&old_der)) == prev_id, "previous device fingerprint mismatch");
    let old = device(&old_der, Some(name))?;
    let der = decode(encoded)?;
    ensure!(hex::encode(Sha256::digest(&der)) == fingerprint, "renewal fingerprint mismatch");
    let cert = device(&der, Some(name))?;
    check_pair(&old, &cert)?;
    let roots = crate::tls::renewal_chain(ca)?;
    // An old leaf may expire after deployment. Its signature still has to
    // verify, but only mTLS decides whether it can fetch the replacement.
    ensure!(roots.iter().any(|root| verify_issuer(&cert, root).is_ok()
            && parse_x509_certificate(root).is_ok_and(|(_, issuer)|
                old.verify_signature(Some(issuer.public_key())).is_ok())),
            "both device certificates must be signed by the same configured client CA");
    Ok(())
}

pub(crate) fn install(files: &TlsFiles, current: [u8; 32], encoded: &str) -> Result<()> {
    let path = &files.cert_file;
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_file() && !meta.permissions().readonly(), "expected a writable device certificate");
    let old_chain = crate::tls::renewal_chain(path)?;
    let [old_der] = old_chain.as_slice() else { anyhow::bail!("renewal requires a single device leaf") };
    ensure!(<[u8;32]>::from(Sha256::digest(old_der)) == current, "device changed during renewal");
    let old = device(old_der, None)?;
    let der = decode(encoded)?;
    let next = device(&der, None)?;
    check_pair(&old, &next)?;
    let roots = crate::tls::renewal_chain(&files.ca_file)?;
    ensure!(roots.iter().any(|ca| verify_issuer(&old, ca).is_ok() && verify_issuer(&next, ca).is_ok()),
            "both device leaves must have the same locally trusted issuer");
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("missing certificate directory")?)?;
    writeln!(file, "-----BEGIN CERTIFICATE-----")?;
    for line in encoded.as_bytes().chunks(64) {
        file.write_all(line)?;
        file.write_all(b"\n")?;
    }
    writeln!(file, "-----END CERTIFICATE-----")?;
    file.as_file().sync_all()?;
    let staged = TlsFiles { cert_file: file.path().to_owned(), key_file: files.key_file.clone(),
                            ca_file: files.ca_file.clone(), mode: None, use_system_ca: false };
    crate::tls::check_device(&staged, None)?;
    ensure!(crate::tls::renewal_chain(path)? == old_chain && path.symlink_metadata()?.is_file(),
            "device changed during renewal");
    file.persist(path).context("atomic device certificate replacement failed")?;
    Ok(())
}

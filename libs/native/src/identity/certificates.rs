use super::{certificate_grant, publish};
use anyhow::{ensure, Context, Result};
use rand::{rngs::OsRng, RngCore};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use sha2::{Digest, Sha256};
use std::{fs::OpenOptions, io::Read, net::IpAddr, path::Path};
use time::{Duration, OffsetDateTime};
use tokio_rustls::rustls::pki_types::ServerName;
use x509_parser::{
    certification_request::X509CertificationRequest,
    oid_registry::{OID_EC_P256, OID_KEY_TYPE_EC_PUBLIC_KEY, OID_SIG_ECDSA_WITH_SHA256},
    parse_x509_certificate,
    pem::parse_x509_pem,
    prelude::FromDer,
};
use zeroize::Zeroizing;

const CA_NAME: &str = "rfrp enrollment CA";

pub(super) fn renew_device(out: &Path, ca_dir: &Path, grant_path: &Path, current: &Path,
                           csr_path: &Path, days: u32, json: bool) -> Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use super::renewal;
    let device = renewal::read_grant(grant_path)?;
    let name = &device.name;
    ensure!(name.len() <= 63 && crate::scram::valid_name(name)
            && name.as_bytes()[0].is_ascii_alphanumeric(), "invalid enrollment name");
    let old = read_der(&bounded(current, "CERTIFICATE")?)?;
    let digest = hex::encode(Sha256::digest(&old));
    ensure!(device.fingerprint.eq_ignore_ascii_case(&digest), "current device differs from grant");
    let ca = read_der(&bounded(&ca_dir.join("ca.pem"), "CERTIFICATE")?)?;
    let cert = renewal::device(&old, Some(name))?;
    renewal::verify_issuer(&cert, &ca)?;
    let csr = read_der(&bounded(csr_path, "CERTIFICATE REQUEST")?)?;
    let mut request = verified_request(&csr, name)?;
    let (_, original) = X509CertificationRequest::from_der(&csr).ok().context("invalid CSR")?;
    ensure!(original.certification_request_info.subject_pki.raw == cert.public_key().raw,
            "renewal requires the original device public key");
    let end = cert.validity().not_after.timestamp();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    if end - now > i64::from(days) * 86400 {
        if json {
            println!("{}", serde_json::json!({"renewed":false, "currentSha256":digest,
                "notAfterUnix":end, "renewBeforeDays":days}));
        } else {
            println!("Device renewal not due. No output directory created.");
        }
        return Ok(());
    }
    let (issuer, key, pem) = load_issuer(ca_dir, &mut request.params)?;
    ensure!(read_der(&pem)? == ca, "CA changed during device renewal");
    let next_end = request.params.not_after.unix_timestamp();
    ensure!(next_end > end, "renewal would not extend device validity");
    let next = request.signed_by(&issuer, &key)?;
    let fingerprint = hex::encode(Sha256::digest(next.der().as_ref()));
    let active = certificate_grant(name, &device.ports, &fingerprint, device.account);
    let delivery = format!("{active}previous_fingerprint = \"{digest}\"\nprevious_der = \"{}\"\nrenewal_der = \"{}\"\n",
                           STANDARD.encode(&old), STANDARD.encode(next.der().as_ref()));
    publish(out, &[("agent.pem", &next.pem()), ("grant.toml", &active), ("renewal.toml", &delivery)])?;
    if json {
        println!("{}", serde_json::json!({"renewed":true,"currentSha256":digest,"sha256":fingerprint,
            "notAfterUnix":next_end, "renewBeforeDays":days, "ports":device.ports}));
    } else {
        println!("Created agent.pem, renewal.toml and grant.toml for {name}. Replacing the old grant disconnects this device.");
    }
    Ok(())
}

fn subject(name: &str) -> DistinguishedName {
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    dn
}

fn serial() -> Result<rcgen::SerialNumber> {
    let mut serial = [0; 19];
    OsRng.try_fill_bytes(&mut serial)?;
    serial[0] |= 1;
    Ok(serial.to_vec().into())
}

fn leaf(name: &str, usage: ExtendedKeyUsagePurpose) -> Result<CertificateParams> {
    let mut params = CertificateParams::default();
    params.distinguished_name = subject(name);
    params.serial_number = Some(serial()?);
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![usage];
    params.use_authority_key_identifier_extension = true;
    params.not_before = OffsetDateTime::now_utc() - Duration::minutes(5);
    params.not_after = params.not_before + Duration::days(90);
    Ok(params)
}

fn gateway_leaf(host: &str) -> Result<CertificateParams> {
    ensure!(
        host.parse::<IpAddr>().is_ok()
            || (ServerName::try_from(host).is_ok()
                && host.len() <= 253
                && host.split('.').all(|label| !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-'))),
        "expected a DNS name or IP literal"
    );
    let mut params = leaf("rfrps", ExtendedKeyUsagePurpose::ServerAuth)?;
    params.subject_alt_names = CertificateParams::new(vec![host.to_owned()])?.subject_alt_names;
    Ok(params)
}

pub(super) fn init(out: &Path, host: &str) -> Result<()> {
    let gateway_params = gateway_leaf(host)?;
    let mut params = CertificateParams::default();
    params.distinguished_name = subject(CA_NAME);
    params.serial_number = Some(serial()?);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = OffsetDateTime::now_utc() - Duration::minutes(5);
    params.not_after = params.not_before + Duration::days(3650);
    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let ca = params.self_signed(&ca_key)?;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let gateway = gateway_params.signed_by(&key, &ca, &ca_key)?;
    publish(
        out,
        &[
            ("ca-key.pem", &Zeroizing::new(ca_key.serialize_pem())),
            ("ca.pem", &ca.pem()),
            ("gateway-key.pem", &Zeroizing::new(key.serialize_pem())),
            ("gateway.pem", &gateway.pem()),
        ],
    )?;
    println!("Created gateway.pem, gateway-key.pem and ca.pem. Keep ca-key.pem offline.");
    Ok(())
}

pub(super) fn renew(out: &Path, ca_dir: &Path, host: &str, current: Option<&Path>,
                    days: u32, json: bool) -> Result<()> {
    let mut params = gateway_leaf(host)?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut previous = None;
    if let Some(path) = current {
        // Never require the private CA key for a scheduled no-op. Only one
        // gateway leaf issued by this enrollment CA is eligible for renewal.
        let pem = bounded(path, "CERTIFICATE")?;
        let der = read_der(&pem)?;
        let (rest, cert) = parse_x509_certificate(&der).ok().context("invalid current gateway certificate")?;
        let san = cert.subject_alternative_name()?.context("missing gateway name")?;
        use x509_parser::extensions::GeneralName;
        let matches = match san.value.general_names.as_slice() {
            [GeneralName::DNSName(name)] => name.eq_ignore_ascii_case(host),
            [GeneralName::IPAddress(ip)] => match host.parse::<IpAddr>() {
                Ok(IpAddr::V4(a)) => *ip == a.octets(),
                Ok(IpAddr::V6(a)) => *ip == a.octets(),
                _ => false,
            },
            _ => false,
        };
        ensure!(rest.is_empty() && matches, "current gateway certificate name differs from --server-name");
        let ca = read_der(&bounded(&ca_dir.join("ca.pem"), "CERTIFICATE")?)?;
        let (rest, issuer) = parse_x509_certificate(&ca).ok().context("invalid CA certificate")?;
        ensure!(rest.is_empty() && issuer.validity().is_valid() && issuer.subject() == cert.issuer()
                && issuer.basic_constraints()?.is_some_and(|b| b.value.ca)
                && issuer.key_usage()?.is_some_and(|u| u.value.key_cert_sign())
                && cert.extended_key_usage()?.is_some_and(|v| v.value.server_auth && !v.value.client_auth)
                && !cert.is_ca() && cert.validity().not_before.timestamp() <= now,
                "current gateway certificate has an invalid issuer, usage or start date");
        cert.verify_signature(Some(issuer.public_key())).context("current gateway signature check failed")?;
        let end = cert.validity().not_after.timestamp();
        let digest = hex::encode(Sha256::digest(&der));
        if end - now > i64::from(days) * 86400 {
            if json {
                println!("{}", serde_json::json!({"renewed":false, "currentSha256":digest,
                    "notAfterUnix":end, "renewBeforeDays":days}));
            } else {
                println!("Renewal not due. No output directory created.");
            }
            return Ok(());
        }
        previous = Some((end, digest, ca));
    }
    let (issuer, ca_key, issuer_pem) = load_issuer(ca_dir, &mut params)?;
    let end = params.not_after.unix_timestamp();
    if let Some((old_end, _, expected_ca)) = &previous {
        ensure!(end > *old_end, "new gateway certificate would not extend validity");
        ensure!(read_der(&issuer_pem)? == *expected_ca, "CA changed during renewal");
    }
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let gateway = params.signed_by(&key, &issuer, &ca_key)?;
    publish(
        out,
        &[
            ("gateway-key.pem", &Zeroizing::new(key.serialize_pem())),
            ("gateway.pem", &gateway.pem()),
        ],
    )?;
    if json {
        println!("{}", serde_json::json!({"renewed":true, "currentSha256":previous.map(|(_,id,_)| id),
            "sha256":hex::encode(Sha256::digest(gateway.der().as_ref())), "notAfterUnix":end,
            "renewBeforeDays":current.map(|_| days)}));
    } else {
        println!("Created gateway.pem and gateway-key.pem. Retain the existing ca.pem.");
    }
    Ok(())
}

pub(super) fn request(out: &Path, name: &str) -> Result<()> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::default();
    params.distinguished_name = subject(name);
    let csr = params.serialize_request(&key)?;
    publish(
        out,
        &[
            ("agent-key.pem", &Zeroizing::new(key.serialize_pem())),
            ("agent.csr", &csr.pem()?),
        ],
    )?;
    println!("Send agent.csr to the issuer. Keep agent-key.pem on this device.");
    println!(
        "CSR SHA-256 {}",
        hex::encode(Sha256::digest(csr.der().as_ref()))
    );
    Ok(())
}

fn bounded(path: &Path, label: &str) -> Result<Zeroizing<String>> {
    const MAX: u64 = 64 * 1024;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(path).with_context(|| format!("open {label}"))?;
    ensure!(file.metadata()?.is_file(), "{label} must be a regular file");
    let mut text = Zeroizing::new(String::new());
    file.take(MAX + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= MAX as usize, "{label} exceeds 64 KiB");
    ensure!(
        text.trim().starts_with(&format!("-----BEGIN {label}-----"))
            && text.trim().ends_with(&format!("-----END {label}-----"))
            && text.matches("-----BEGIN ").count() == 1
            && text.matches("-----END ").count() == 1,
        "expected one PEM {label}"
    );
    Ok(text)
}

fn read_der(text: &str) -> Result<Vec<u8>> {
    let (_, pem) = parse_x509_pem(text.trim().as_bytes())
        .ok()
        .context("invalid PEM")?;
    Ok(pem.contents)
}

fn verified_request(csr: &[u8], name: &str) -> Result<CertificateSigningRequestParams> {
    let (rest, req) = X509CertificationRequest::from_der(csr)
        .ok()
        .context("invalid CSR")?;
    let info = &req.certification_request_info;
    let alg = &info.subject_pki.algorithm;
    ensure!(
        rest.is_empty() && info.version.0 == 0 && info.attributes().is_empty(),
        "expected a single PKCS#10 request without extensions or attributes"
    );
    ensure!(
        alg.algorithm == OID_KEY_TYPE_EC_PUBLIC_KEY
            && alg
                .parameters
                .as_ref()
                .and_then(|p| p.as_oid().ok())
                .as_ref()
                == Some(&OID_EC_P256)
            && req.signature_algorithm.algorithm == OID_SIG_ECDSA_WITH_SHA256,
        "expected a P-256 SHA-256 request"
    );
    ensure!(
        info.subject.iter_attributes().count() == 1
            && info
                .subject
                .iter_common_name()
                .next()
                .and_then(|v| v.as_str().ok())
                == Some(name),
        "CSR common name must match --name"
    );
    // rcgen verifies the request signature. Only the verified key is retained.
    let mut request = CertificateSigningRequestParams::from_der(&csr.into())
        .context("invalid CSR signature or public key")?;
    request.params = leaf(name, ExtendedKeyUsagePurpose::ClientAuth)?;
    Ok(request)
}

fn load_issuer(
    ca_dir: &Path,
    leaf: &mut CertificateParams,
) -> Result<(rcgen::Certificate, KeyPair, Zeroizing<String>)> {
    let pem = bounded(&ca_dir.join("ca.pem"), "CERTIFICATE")?;
    let der = read_der(&pem)?;
    let (rest, ca) = parse_x509_certificate(&der)
        .ok()
        .context("invalid CA certificate")?;
    ensure!(
        rest.is_empty()
            && ca.subject() == ca.issuer()
            && ca.validity().is_valid()
            && ca.subject().iter_attributes().count() == 1
            && ca
                .subject()
                .iter_common_name()
                .next()
                .and_then(|v| v.as_str().ok())
                == Some(CA_NAME)
            && ca
                .basic_constraints()?
                .is_some_and(|b| b.value.ca && b.value.path_len_constraint == Some(0))
            && ca.key_usage()?.is_some_and(|u| u.value.key_cert_sign()),
        "expected a valid rfrp enrollment CA from id init"
    );
    ca.verify_signature(None).context("invalid CA signature")?;
    let key = KeyPair::from_pem(&bounded(&ca_dir.join("ca-key.pem"), "PRIVATE KEY")?)?;
    ensure!(
        key.algorithm() == &PKCS_ECDSA_P256_SHA256 && ca.public_key().raw == key.public_key_der(),
        "CA key does not match ca.pem"
    );
    let params = CertificateParams::from_ca_cert_der(&der.as_slice().into())?;
    leaf.not_before = leaf.not_before.max(params.not_before);
    leaf.not_after = leaf.not_after.min(params.not_after);
    ensure!(
        leaf.not_after > OffsetDateTime::now_utc(),
        "enrollment CA has expired"
    );
    Ok((params.self_signed(&key)?, key, pem))
}

pub(super) fn issue(
    out: &Path,
    ca_dir: &Path,
    csr_path: &Path,
    name: &str,
    ports: &[u16],
    expected: Option<&str>,
    account: bool,
) -> Result<()> {
    let csr = read_der(&bounded(csr_path, "CERTIFICATE REQUEST")?)?;
    let digest = hex::encode(Sha256::digest(&csr));
    if let Some(expected) = expected {
        ensure!(
            digest.eq_ignore_ascii_case(expected),
            "CSR SHA-256 mismatch"
        );
    }
    let mut request = verified_request(&csr, name)?;
    let (issuer, key, pem) = load_issuer(ca_dir, &mut request.params)?;
    let cert = request.signed_by(&issuer, &key)?;
    let fingerprint = hex::encode(Sha256::digest(cert.der().as_ref()));
    let grant = certificate_grant(name, ports, &fingerprint, account);
    publish(
        out,
        &[
            ("agent.pem", &cert.pem()),
            ("ca.pem", &pem),
            ("grant.toml", &grant),
        ],
    )?;
    println!("CSR SHA-256 {digest}\nCreated agent.pem, ca.pem and grant.toml for {name}.");
    Ok(())
}

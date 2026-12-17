use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio_rustls::{rustls, TlsConnector};

use crate::config::Tls;

pub fn for_gateway(config: &crate::config::Config) -> Result<Option<TlsConnector>> {
    if config.tunnel_tls() {
        config.tls_server_name()?;
        if config.transport.tls.trusted_ca_file.is_none() && !config.transport.tls.use_system_ca {
            config.log.warn(format_args!("frp compatibility TLS: server identity is unverified; set transport.tls.trustedCaFile or transport.tls.useSystemCa to verify frps"));
        }
        let independent_tcp = config.protocol() == "tcp"
            && config.transport.tcp_mux == Some(false) && config.virtual_link.is_none();
        Ok(Some(connector(&config.transport.tls, independent_tcp)?))
    } else {
        Ok(None)
    }
}

fn connector(settings: &Tls, independent_tcp: bool) -> Result<TlsConnector> {
    let mut builder = rustls::ClientConfig::builder();
    if independent_tcp {
        // Each replacement work connection creates a fresh key share on the
        // runtime worker, even with TLS 1.3 resumption. Keep all fallbacks.
        let mut provider = (**builder.crypto_provider()).clone();
        let groups = &mut provider.kx_groups;
        if groups.first().is_some_and(|g| g.name() == rustls::NamedGroup::secp384r1) {
            if let Some(pos) = groups.iter().position(|g| g.name() == rustls::NamedGroup::X25519) {
                groups[..=pos].rotate_right(1);
                builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
                    .with_safe_default_protocol_versions()?;
            }
        }
    }
    let builder = if settings.trusted_ca_file.is_some() || settings.use_system_ca {
        let mut roots = match &settings.trusted_ca_file {
            Some(path) => rfrp_native::tls::trust_roots(path)
                .context("loading transport.tls.trustedCaFile")?,
            None => rustls::RootCertStore::empty(),
        };
        if settings.use_system_ca {
            let system = rustls_native_certs::load_native_certs();
            ensure!(
                !system.certs.is_empty() || system.errors.is_empty(),
                "could not load system CA certificates"
            );
            roots.add_parsable_certificates(system.certs);
        }
        ensure!(
            !roots.is_empty(),
            "no trusted server CA certificates available"
        );
        builder.with_root_certificates(roots)
    } else {
        let provider = Arc::clone(builder.crypto_provider());
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(OfficialEphemeralCertificate(provider)))
    };
    let config = match (&settings.cert_file, &settings.key_file) {
        (Some(cert), Some(key)) => builder
            .with_client_auth_cert(
                rfrp_native::tls::certificates(cert)?,
                rfrp_native::tls::private_key(key)?,
            )
            .context("loading client TLS identity")?,
        (None, None) => builder.with_no_client_auth(),
        _ => anyhow::bail!("configure both transport.tls.certFile and keyFile"),
    };
    Ok(TlsConnector::from(Arc::new(config)))
}

#[test]
fn independent_tcp_keeps_provider_groups_and_prefers_x25519() {
    let groups = |independent| {
        connector(&Tls::default(), independent).unwrap().config()
            .crypto_provider().kx_groups.iter().map(|g| g.name()).collect::<Vec<_>>()
    };
    let mut expected = groups(false);
    assert!(expected.contains(&rustls::NamedGroup::secp384r1));
    assert!(expected.contains(&rustls::NamedGroup::X25519));
    expected.sort_by_key(|g| *g != rustls::NamedGroup::X25519);
    assert_eq!(groups(true), expected);
}

/// v0.72.0 frpc accepts the server's generated ephemeral certificate when the
/// operator hasn't configured trusted roots. Restrict that behavior to this mode.
#[derive(Debug)]
struct OfficialEphemeralCertificate(Arc<rustls::crypto::CryptoProvider>);

/// v0.72.0 uses an unverified certificate chain for XTCP peers and http2https
/// backends. Keep this policy in the frp adapter and still verify handshake signatures.
pub fn frp_compat_tls_client() -> rustls::ClientConfig {
    let builder = rustls::ClientConfig::builder();
    let provider = builder.crypto_provider().clone();
    builder.dangerous().with_custom_certificate_verifier(Arc::new(OfficialEphemeralCertificate(provider)))
        .with_no_client_auth()
}

impl ServerCertVerifier for OfficialEphemeralCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

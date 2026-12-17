//! A temporary leaf proves possession of the handshake key only. The
//! TLS stream stays private until both SCRAM-PLUS proofs have succeeded.
use super::*;
use crate::scram;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use std::sync::RwLock;
use time::{Duration, OffsetDateTime};

const TEMP_NAME: &str = "native.rfrp.invalid";
const AUTO: &[u8] = b"rfrp/token-auto/1";
const FILE: &[u8] = b"rfrp/token-file/1";
const DAYS: i64 = 90;
const RENEW: i64 = 30 * 86400;

struct Material {
    acceptor: TlsAcceptor,
    certificate: Certificate,
    start: i64,
    end: i64,
}

impl Material {
    fn build(files: Option<&TlsFiles>, now: OffsetDateTime) -> Result<Self> {
        let (chain, key) = match files {
            None => {
                let mut params = rcgen::CertificateParams::new(vec![TEMP_NAME.into()])?;
                params.not_before = now - Duration::minutes(5);
                params.not_after = params.not_before + Duration::days(DAYS);
                params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
                params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
                let key = rcgen::KeyPair::generate()?;
                let cert = params.self_signed(&key)?;
                (
                    vec![cert.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
                )
            }
            Some(f) => listener_identity(&f.cert_file, &f.key_file)?,
        };
        let certificate = Certificate::from_chain(&chain, files.is_none())?;
        let (start, end) = certificate
            .validity_period()
            .context("invalid TLS validity")?;
        ensure!(
            (start..end).contains(&now.unix_timestamp()),
            "gateway certificate outside validity period"
        );
        let mut cfg =
            rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .with_no_client_auth()
                .with_single_cert(chain, key)?;
        cfg.send_tls13_tickets = 0;
        cfg.alpn_protocols = vec![if files.is_some() { FILE } else { AUTO }.to_vec()];
        Ok(Self {
            acceptor: TlsAcceptor::from(Arc::new(cfg)),
            certificate,
            start,
            end,
        })
    }
}

pub(crate) struct Server {
    live: RwLock<Material>,
    alpn: &'static [u8],
    verifier: scram::Verifier,
    pub(crate) grant: Arc<crate::config::Grant>,
}

impl Server {
    pub(crate) fn new(auth: &crate::token::Auth, files: Option<&TlsFiles>) -> Result<Self> {
        // The token is uniformly random. Derive the server verifier once per process.
        let creds = mercurio_scram::StoredCredentials::generate(auth.secret(), 4096)?;
        let verifier = scram::Verifier {
            salt: creds.salt,
            iterations: creds.iterations,
            stored_key: creds.stored_key,
            server_key: creds.server_key,
        };
        verifier.validate()?;
        Ok(Self {
            live: RwLock::new(Material::build(files, OffsetDateTime::now_utc())?),
            alpn: if files.is_some() { FILE } else { AUTO },
            verifier,
            grant: Arc::new(crate::config::Grant::shared(auth.policy()?)),
        })
    }

    pub(crate) fn current(&self) -> Certificate {
        self.live.read().unwrap().certificate
    }

    fn rotate(&self, now: OffsetDateTime) -> Result<()> {
        if self.alpn == AUTO && self.live.read().unwrap().end - now.unix_timestamp() <= RENEW {
            let next = Material::build(None, now)?;
            *self.live.write().unwrap() = next;
        }
        Ok(())
    }

    pub(crate) async fn watch(&self) {
        loop {
            let delay = if self.rotate(OffsetDateTime::now_utc()).is_err() {
                eprintln!("automatic certificate renewal failed, retrying in 60 seconds");
                60
            } else {
                3600
            };
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        }
    }

    pub(crate) async fn accept(
        &self,
        socket: tokio::net::TcpStream,
    ) -> Result<(
        tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
        String,
    )> {
        let acceptor = {
            let state = self.live.read().unwrap();
            ensure!(
                (state.start..state.end).contains(&OffsetDateTime::now_utc().unix_timestamp()),
                "gateway certificate outside validity period"
            );
            state.acceptor.clone()
        };
        let mut wire = acceptor.accept(socket).await?;
        let tls = wire.get_ref().1;
        ensure!(
            tls.alpn_protocol() == Some(self.alpn),
            "native TLS protocol mismatch"
        );
        let binding =
            tls.export_keying_material([0; 32], mercurio_scram::TLS_EXPORTER_LABEL, Some(&[]))?;
        // Device identifiers and route metadata are private until the gateway
        // has proved knowledge of the shared secret on this particular wire.
        use tokio::io::AsyncReadExt;
        scram::server_proof(&mut wire, |name| (name == "shared").then_some(&self.verifier), Some(binding)).await?;
        let len = wire.read_u8().await? as usize;
        ensure!((1..=64).contains(&len), "invalid client id length");
        let mut bytes = vec![0;len];
        wire.read_exact(&mut bytes).await?;
        let id = String::from_utf8(bytes)?;
        ensure!(scram::valid_name(&id), "invalid client id");
        Ok((wire, id))
    }
}

#[derive(Debug)]
struct TemporaryLeaf;

impl ServerCertVerifier for TemporaryLeaf {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let reject = || {
            rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            )
        };
        let (rest, x509) =
            x509_parser::parse_x509_certificate(leaf.as_ref()).map_err(|_| reject())?;
        let period = x509.validity();
        if !intermediates.is_empty()
            || !rest.is_empty()
            || x509.issuer() != x509.subject()
            || period
                .not_after
                .timestamp()
                .checked_sub(period.not_before.timestamp())
                != Some(DAYS * 86400)
            || now.as_secs() as i64 >= period.not_after.timestamp()
            || x509.verify_signature(None).is_err()
        {
            return Err(reject());
        }
        // Check the presented leaf as its own anchor for this handshake only.
        // WebPKI checks time, EKU and protocol name. Identity requires SCRAM-PLUS.
        let mut roots = RootCertStore::empty();
        roots.add(leaf.clone().into_owned())?;
        rustls::client::WebPkiServerVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|_| reject())?
            .verify_server_cert(leaf, intermediates, name, &[], now)
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            msg,
            cert,
            sig,
            &rustls::crypto::CryptoProvider::get_default()
                .ok_or_else(|| rustls::Error::General("TLS provider unavailable".into()))?
                .signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}

pub(crate) struct Client {
    connector: TlsConnector,
    name: ServerName<'static>,
    alpn: &'static [u8],
}

impl Client {
    pub(crate) fn new(cfg: &crate::config::ClientConfig) -> Result<Self> {
        let builder =
            rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13]);
        let (mut config, name, alpn) = if let Some(f) = &cfg.tls {
            let roots = if f.use_system_ca {
                system_roots()
            } else {
                trust_roots(&f.ca_file)?
            };
            (
                builder.with_root_certificates(roots).with_no_client_auth(),
                ServerName::try_from(cfg.server_name.clone())?,
                FILE,
            )
        } else {
            (
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(TemporaryLeaf))
                    .with_no_client_auth(),
                ServerName::try_from(TEMP_NAME)?,
                AUTO,
            )
        };
        config.resumption = rustls::client::Resumption::disabled();
        config.alpn_protocols = vec![alpn.to_vec()];
        Ok(Self {
            connector: TlsConnector::from(Arc::new(config)),
            name,
            alpn,
        })
    }
    pub(crate) async fn connect(
        &self,
        socket: tokio::net::TcpStream,
        cfg: &crate::config::ClientConfig,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
        let mut wire = self.connector.connect(self.name.clone(), socket).await?;
        let tls = wire.get_ref().1;
        ensure!(
            tls.alpn_protocol() == Some(self.alpn),
            "native TLS protocol mismatch"
        );
        let binding =
            tls.export_keying_material([0; 32], mercurio_scram::TLS_EXPORTER_LABEL, Some(&[]))?;
        scram::client_proof(
            &mut wire,
            "shared",
            cfg.auth.as_ref().context("missing token")?.secret(),
            Some(binding),
        )
        .await?;
        use tokio::io::AsyncWriteExt;
        let id = cfg.client_id.as_deref().context("missing client_id")?;
        ensure!(scram::valid_name(id), "invalid client_id");
        let mut frame = Vec::with_capacity(id.len()+1);
        frame.push(id.len() as u8);
        frame.extend_from_slice(id.as_bytes());
        wire.write_all(&frame).await?;
        Ok(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rotation_keeps_existing_authenticated_stream_and_replaces_leaf() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let auth = format!("[auth]\nmethod='token'\ntoken='{}'", *crate::token::generate()?);
        let cfg = crate::config::ServerConfig::parse(Path::new("rfrps.toml"), &auth)?;
        let client_cfg = crate::config::ClientConfig::parse(Path::new("rfrpc.toml"),
            &format!("server='{addr}'\nclient_id='quick'\n{auth}"))?;
        let server = Server::new(cfg.auth.as_ref().unwrap(), None)?;
        let client = Client::new(&client_cfg)?;
        let open = || async {
            let ((server_side,id), client_side) = tokio::try_join!(
                async { server.accept(listener.accept().await?.0).await },
                async { client.connect(tokio::net::TcpStream::connect(addr).await?, &client_cfg).await }
            )?;
            assert_eq!(id, "quick");
            let peer = Certificate::from_peer(client_side.get_ref().1.peer_certificates().unwrap()).unwrap();
            assert_eq!(peer.fingerprint(), server.current().fingerprint());
            Ok::<_,anyhow::Error>((server_side,client_side,peer))
        };
        let (mut old, mut original, before) = open().await?;
        // Move just the replacement deadline forward without falsifying the TLS verifier clock.
        server.live.write().unwrap().end = OffsetDateTime::now_utc().unix_timestamp() + RENEW;
        server.rotate(OffsetDateTime::now_utc())?;
        let (_, _, after) = open().await?;
        assert_ne!(before.fingerprint(), after.fingerprint());
        old.write_all(b"live").await?;
        let mut buf = [0u8;4];
        original.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"live");
        Ok(())
    }

    #[test]
    fn rotation_preserves_old_material_until_thirty_days_remaining() {
        let mut cfg: crate::config::ServerConfig = toml::from_str(&format!(
            "[auth]\nmethod='token'\ntoken='{}'",
            *crate::token::generate().unwrap()
        ))
        .unwrap();
        let auth = cfg.auth.as_mut().unwrap();
        auth.load(Path::new("test.toml"), Some([7443, 7500]))
            .unwrap();
        let s = Server::new(auth, None).unwrap();
        let initial = s.current();
        let (start, end) = initial.validity_period().unwrap();
        assert_eq!(end - start, 90 * 86400);
        let due = OffsetDateTime::from_unix_timestamp(end - RENEW).unwrap();
        s.rotate(due - Duration::seconds(1)).unwrap();
        assert_eq!(initial.fingerprint(), s.current().fingerprint());
        s.rotate(due).unwrap();
        assert_ne!(initial.fingerprint(), s.current().fingerprint());
        assert_eq!(
            s.current().validity_period().unwrap().1,
            due.unix_timestamp() - 300 + 90 * 86400
        );
    }
}

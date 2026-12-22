//! Native account admission over TLS. Automatic leaves need a bound Token
//! proof. File-backed listeners can also verify mTLS and OIDC accounts.
mod accounts;
use super::*;
use crate::config::{Grant, Protocol, ServerConfig};
use crate::diagnostics::Failure;
use crate::{scram, token::Auth};
pub(crate) use accounts::AccountId;
use accounts::{Accounts, Credential};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use std::sync::RwLock;
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const TEMP_NAME: &str = "native.rfrp.invalid";
const AUTO: &[u8] = b"rfrp/account-auto/1";
pub(super) const FILE: &[u8] = b"rfrp/account-file/1";
const MTLS: u8 = 2;
const OIDC: u8 = 3;
const DAYS: i64 = 90;
const RENEW: i64 = 30 * 86400;

struct Material {
    protocol: Protocol,
    changes: tokio::sync::watch::Sender<(u64, [u8; 32])>,
    acceptor: TlsAcceptor,
    certificate: Certificate,
    end: i64,
}

impl Material {
    fn generate(now: OffsetDateTime, protocol: Protocol) -> Result<Self> {
        let mut params = rcgen::CertificateParams::new(vec![TEMP_NAME.into()])?;
        params.not_before = now - Duration::minutes(5);
        params.not_after = params.not_before + Duration::days(DAYS);
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        let chain = vec![cert.der().clone()];
        let certificate = Certificate::from_chain(&chain, true)?;
        let (_, end) = certificate
            .validity_period()
            .context("invalid TLS validity")?;
        let cfg =
            rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .with_no_client_auth()
                .with_single_cert(
                    chain,
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
                )?;
        Ok(Self {
            protocol,
            changes: tokio::sync::watch::channel((1, certificate.fingerprint())).0,
            acceptor: super::gateway_acceptor(cfg, AUTO, protocol == Protocol::Tcp),
            certificate,
            end,
        })
    }
}

#[derive(Clone)]
enum Live {
    Automatic(Arc<RwLock<Material>>),
    File(Arc<ServerIdentity>),
}

fn mtls_only(auth: &Auth) -> bool {
    auth.has_mtls()
        && auth
            .accounts()
            .all(|(_, account)| !account.enabled() || account.method() == "mtls")
}

fn material(config: &ServerConfig) -> Result<Live> {
    let auth = config
        .auth
        .as_ref()
        .context("missing account configuration")?;
    if let Some(files) = &config.tls {
        let id = ServerIdentity::load_accounts(
            files,
            config.gateway_ca_file.as_deref(),
            config.auto_reload_tls,
            config.transport.protocol,
        )?;
        ensure!(
            !auth.has_mtls() || id.required.is_some(),
            "mTLS requires a client CA in tls.ca_file"
        );
        Ok(Live::File(Arc::new(id)))
    } else {
        ensure!(
            !auth.has_oidc() && !auth.has_mtls(),
            "OIDC and mTLS require a gateway certificate"
        );
        Ok(Live::Automatic(Arc::new(RwLock::new(Material::generate(
            OffsetDateTime::now_utc(),
            config.transport.protocol,
        )?))))
    }
}

pub(crate) fn verify_material(config: &ServerConfig) -> Result<()> {
    material(config).map(drop)
}

pub(crate) enum Identity {
    Work(crate::session::work_auth::Header),
    Device(String),
    Renewal {
        account: AccountId,
        instance: String,
        previous: [u8; 32],
    },
    Account {
        account: AccountId,
        instance: String,
        oidc: Option<crate::oidc::Session>,
    },
}

pub(crate) struct Server {
    live: Live,
    alpn: &'static [u8],
    oidc: Option<Arc<crate::oidc::Authority>>,
    users: Arc<Accounts>,
    require_cert: bool,
}

async fn read_name(wire: &mut (impl AsyncRead + Unpin), len: u8) -> Result<String> {
    ensure!((1..=64).contains(&len), "invalid identity length");
    let mut bytes = vec![0; usize::from(len)];
    wire.read_exact(&mut bytes).await?;
    let id = String::from_utf8(bytes).context("invalid identity encoding")?;
    ensure!(scram::valid_name(&id), "invalid identity");
    Ok(id)
}

impl Server {
    pub(crate) fn new(config: &ServerConfig) -> Result<Self> {
        let auth = config
            .auth
            .as_ref()
            .context("missing account configuration")?;
        let live = material(config)?;
        let oidc = auth
            .oidc
            .as_ref()
            .map(|s| s.authority().map(Arc::new))
            .transpose()?;
        Ok(Self {
            live,
            alpn: if config.tls.is_some() { FILE } else { AUTO },
            oidc,
            users: Arc::new(Accounts::compile(auth, None)?),
            require_cert: mtls_only(auth),
        })
    }

    pub(crate) fn client_ca_count(&self) -> usize {
        self.server_identity().map_or(0, |id| id.roots.len())
    }

    pub(crate) fn server_identity(&self) -> Option<&ServerIdentity> {
        match &self.live {
            Live::File(id) => Some(id),
            Live::Automatic(_) => None,
        }
    }

    pub(crate) fn with_identity(&self, files: ServerIdentity) -> Result<Self> {
        let old = self
            .server_identity()
            .context("cannot replace automatic credentials")?;
        ensure!(
            old.roots.is_empty() == files.roots.is_empty()
                && (files.roots.is_empty() || files.required.is_some()),
            "cannot change TLS account capabilities during rotation"
        );
        Ok(Self {
            live: Live::File(Arc::new(files)),
            alpn: self.alpn,
            oidc: self.oidc.clone(),
            users: self.users.clone(),
            require_cert: self.require_cert,
        })
    }

    pub(crate) fn current(&self) -> Certificate {
        match &self.live {
            Live::Automatic(live) => live.read().unwrap().certificate,
            Live::File(id) => id.certificate,
        }
    }

    pub(crate) fn changes(&self) -> Option<tokio::sync::watch::Receiver<(u64, [u8;32])>> {
        match &self.live {
            Live::Automatic(live) => Some(live.read().unwrap().changes.subscribe()),
            Live::File(_) => None,
        }
    }

    fn rotate(&self, now: OffsetDateTime) -> Result<()> {
        if let Live::Automatic(live) = &self.live {
            let current = live.read().unwrap();
            if current.end - now.unix_timestamp() <= RENEW {
                let protocol = current.protocol;
                drop(current);
                let mut next = Material::generate(now, protocol)?;
                let mut state = live.write().unwrap();
                next.changes = state.changes.clone();
                let revision = next.changes.borrow().0.checked_add(1).context("certificate revision exhausted")?;
                *state = next;
                state.changes.send_replace((revision, state.certificate.fingerprint()));
            }
        }
        Ok(())
    }

    pub(crate) fn renewal_delay(&self) -> std::time::Duration {
        let delay = if self.rotate(OffsetDateTime::now_utc()).is_err() {
            eprintln!("automatic certificate renewal failed, retrying in 60 seconds");
            60
        } else {
            3600
        };
        std::time::Duration::from_secs(delay)
    }

    pub(crate) fn acceptor(&self) -> Result<TlsAcceptor> {
        let (acceptor, cert) = match &self.live {
            Live::Automatic(live) => {
                let state = live.read().unwrap();
                (state.acceptor.clone(), state.certificate)
            }
            Live::File(id) => {
                let acceptor = if self.require_cert {
                    id.required.as_ref().context("missing mTLS verifier")?
                } else {
                    &id.acceptor
                };
                (acceptor.clone(), id.certificate)
            }
        };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        ensure!(
            cert.validity_period()
                .is_some_and(|(start, end)| (start..end).contains(&now)),
            "gateway certificate outside validity period"
        );
        Ok(acceptor)
    }

    pub(crate) async fn accept<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        &self,
        socket: S,
    ) -> Result<(tokio_rustls::server::TlsStream<S>, Identity)> {
        let mut wire = self.acceptor()?.accept(socket).await?;
        let tls = wire.get_ref().1;
        ensure!(
            tls.alpn_protocol() == Some(self.alpn),
            "native TLS protocol mismatch"
        );
        // A ticket authenticates only the channel. Restrict resumed connections
        // to the work proof, which uses a separate exporter for each new socket.
        let binding = if tls.handshake_kind() == Some(rustls::HandshakeKind::Resumed) {
            None
        } else {
            Some(tls.export_keying_material([0; 32], mercurio_scram::TLS_EXPORTER_LABEL, Some(&[]))?)
        };
        let peer = tls.peer_certificates().and_then(Certificate::from_peer);
        let id = self.prove(&mut wire, binding, peer).await?;
        Ok((wire, id))
    }

    pub(crate) async fn prove(
        &self,
        wire: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
        login_binding: Option<[u8; 32]>,
        peer: Option<Certificate>,
    ) -> Result<Identity> {
        let method = wire.read_u8().await?;
        // An authenticated leaf is only meaningful for a certificate
        // account. Never retry another method after any failed proof.
        ensure!(
            (method == MTLS) == peer.is_some(),
            "account authentication failed"
        );
        if method == crate::session::work_auth::METHOD {
            return Ok(Identity::Work(crate::session::work_auth::Header::read(wire).await?));
        }
        let binding = login_binding.context("resumed TLS requires work authorization")?;
        let account = match method {
            scram::TOKEN => {
                let name = scram::server_proof(
                    wire,
                    |name| {
                        let id = AccountId::from_scram(name)?;
                        match self.users.credential(&id)? {
                            Credential::Token(verifier) => Some(verifier),
                            _ => None,
                        }
                    },
                    Some(binding),
                )
                .await?;
                AccountId::from_scram(&name).context("invalid account")?
            }
            MTLS | OIDC => {
                let len = wire.read_u8().await?;
                if len == 0 {
                    AccountId::Global
                } else {
                    AccountId::User(read_name(wire, len).await?)
                }
            }
            _ => anyhow::bail!("unexpected authentication method"),
        };
        let len = wire.read_u8().await?;
        let instance = read_name(wire, len).await?;
        let oidc = match method {
            MTLS => {
                let fingerprint = peer.context("missing client certificate")?.fingerprint();
                if self
                    .delivery(&account)
                    .is_some_and(|(previous, _)| previous == fingerprint)
                {
                    return Ok(Identity::Renewal {
                        account,
                        instance,
                        previous: fingerprint,
                    });
                }
                ensure!(
                    matches!(self.users.credential(&account), Some(Credential::Mtls(expected))
                    if *expected == fingerprint),
                    "account authentication failed"
                );
                None
            }
            OIDC => {
                let authority = self
                    .oidc
                    .as_ref()
                    .context("account authentication failed")?;
                let subject = match self.users.credential(&account) {
                    Some(Credential::Oidc(sub)) => Some(sub.as_str()),
                    _ => None,
                };
                Some(authority.authenticate(wire, &instance, subject).await?)
            }
            _ => None,
        };
        Ok(Identity::Account {
            account,
            instance,
            oidc,
        })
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
    secret: Option<zeroize::Zeroizing<String>>,
    pub(crate) certificate: Option<Certificate>,
    pub(crate) oidc: Option<Arc<crate::oidc::Source>>,
    pub(crate) connector: TlsConnector,
    pub(crate) name: ServerName<'static>,
    alpn: &'static [u8],
}

impl Client {
    pub(crate) fn roots(cfg: &crate::config::ClientConfig) -> Result<Option<RootCertStore>> {
        let Some(files) = &cfg.tls else {
            return Ok(None);
        };
        let roots = if files.use_system_ca {
            system_roots()
        } else if cfg.reload_ca_on_reconnect {
            rotation_roots(&files.ca_file)?
        } else {
            rotation::roots(&files.ca_file, false)?.0
        };
        ensure!(!roots.is_empty(), "no trusted gateway CA certificates");
        Ok(Some(roots))
    }

    pub(crate) fn new(
        cfg: &crate::config::ClientConfig,
        roots: Option<RootCertStore>,
    ) -> Result<Self> {
        let auth = cfg.auth.as_ref().context("missing native auth")?;
        ensure!(
            auth.oidc.is_some() == (auth.method() == "oidc"),
            "incorrect OIDC client method"
        );
        let oidc = auth
            .oidc
            .as_ref()
            .map(|o| o.source(auth.exec).map(Arc::new))
            .transpose()?;
        ensure!(
            auth.method() == "token" || cfg.tls.is_some(),
            "client certificates and OIDC require verified gateway TLS"
        );
        let mut certificate = None;
        let builder = super::client_builder(super::independent_tcp(cfg))?;
        let (mut config, name, alpn) = if let Some(f) = &cfg.tls {
            let roots = roots.context("missing gateway trust roots")?;
            let builder = builder.with_root_certificates(roots);
            let cfg_tls = if auth.method() == "mtls" {
                let (chain, key) = listener_identity(&f.cert_file, &f.key_file)
                    .context("check auth.cert_file and auth.key_file")?;
                check_client_leaf(&chain[0])?;
                certificate = Some(Certificate::from_chain(&chain, false)?);
                builder
                    .with_client_auth_cert(chain, key)
                    .context("client certificate and private key must match")?
            } else {
                builder.with_no_client_auth()
            };
            (
                cfg_tls,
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
        // A fresh connector is built on every login. The cache belongs to this
        // control session alone, including services switched to independent TCP.
        config.resumption = if auth.method() == "token" && cfg.transport.protocol == Protocol::Tcp {
            rustls::client::Resumption::in_memory_sessions(8)
        } else {
            rustls::client::Resumption::disabled()
        };
        config.enable_early_data = false;
        config.alpn_protocols = vec![alpn.to_vec()];
        Ok(Self {
            certificate,
            secret: (auth.method() == "token")
                .then(|| {
                    auth.session_secret()
                        .map(|secret| scram::token_password(&secret))
                })
                .transpose()?,
            connector: TlsConnector::from(Arc::new(config)),
            oidc,
            name,
            alpn,
        })
    }
    #[cfg(test)]
    pub(crate) async fn connect<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        &self,
        socket: S,
        cfg: &crate::config::ClientConfig,
    ) -> Result<tokio_rustls::client::TlsStream<S>> {
        self.open(socket, cfg, false).await
    }

    pub(crate) async fn open<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        &self, socket: S, cfg: &crate::config::ClientConfig, work: bool,
    ) -> Result<tokio_rustls::client::TlsStream<S>> {
        let mut wire = self
            .connector
            .connect(self.name.clone(), socket)
            .await
            .map_err(|e| Failure::tls(&e, false))?;
        let tls = wire.get_ref().1;
        ensure!(
            tls.alpn_protocol() == Some(self.alpn),
            Failure::new(
                "tls_protocol",
                "Native TLS protocol mismatch. Check transport.protocol and TLS mode on both peers"
            )
        );
        if tls.handshake_kind() == Some(rustls::HandshakeKind::Resumed) {
            ensure!(work, "control login requires a full TLS handshake");
            // rustls restores the verified chain without rechecking its dates.
            let now = OffsetDateTime::now_utc().unix_timestamp();
            ensure!(
                tls.peer_certificates().is_some_and(|chain| certificate::current(chain, now)),
                "resumed gateway certificate outside validity period"
            );
        }
        if work {
            ensure!(self.secret.is_some(), "session authorization requires Token");
            return Ok(wire);
        }
        let binding =
            tls.export_keying_material([0; 32], mercurio_scram::TLS_EXPORTER_LABEL, Some(&[]))?;
        self.prove(&mut wire, cfg, binding).await.map_err(|_| {
            if self.oidc.is_some() {
                Failure::new("oidc_handshake", "Gateway OIDC handshake failed. Check auth.name, OIDC credential source and gateway issuer settings")
            } else {
                Failure::new("authentication_failed", "Gateway authentication failed. Check auth.name, account credentials and the selected native authentication method")
            }
        })?;
        Ok(wire)
    }

    pub(crate) async fn prove(
        &self,
        wire: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
        cfg: &crate::config::ClientConfig,
        binding: [u8; 32],
    ) -> Result<()> {
        let auth = cfg
            .auth
            .as_ref()
            .context("missing account authentication")?;
        let instance = cfg.client_id.as_deref().context("missing client_id")?;
        ensure!(scram::valid_name(instance), "invalid client_id");
        let name = auth.name();
        ensure!(name.is_none_or(scram::valid_name), "invalid auth.name");
        let mut frame = Vec::with_capacity(3 + 64 + 64 + crate::oidc::PREFACE.len());
        if auth.method() == "token" {
            // Do not disclose the instance or its services until the peer
            // has proved possession of this account's key on this channel.
            let secret = self.secret.as_ref().context("missing account token")?;
            ensure!(
                !secret.is_empty(),
                "resolve auth.token_command before starting the client"
            );
            let login = AccountId::from(name).scram_name();
            scram::client_proof(wire, &login, secret, Some(binding)).await?;
        } else {
            frame.push(match auth.method() {
                "mtls" => MTLS,
                "oidc" => OIDC,
                _ => anyhow::bail!("unsupported account method"),
            });
            let name = name.unwrap_or_default();
            frame.push(name.len() as u8);
            frame.extend_from_slice(name.as_bytes());
        }
        frame.push(instance.len() as u8);
        frame.extend_from_slice(instance.as_bytes());
        if self.oidc.is_some() {
            frame.extend_from_slice(crate::oidc::PREFACE);
        }
        wire.write_all(&frame).await?;
        wire.flush().await?;
        if let Some(source) = &self.oidc {
            source.prove(wire).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests_accounts;

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rotation_keeps_existing_authenticated_stream_and_replaces_leaf() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let auth = format!(
            "[auth]\nmethod='token'\ntoken='{}'",
            *crate::token::generate()?
        );
        let cfg = crate::config::ServerConfig::parse(Path::new("rfrps.toml"), &auth)?;
        let client_cfg = crate::config::ClientConfig::parse(
            Path::new("rfrpc.toml"),
            &format!("server='{addr}'\nclient_id='quick'\n{auth}"),
        )?;
        let server = Server::new(&cfg)?;
        let client = Client::new(&client_cfg, Client::roots(&client_cfg)?)?;
        let open = || async {
            let ((server_side, id), client_side) = tokio::try_join!(
                async { server.accept(listener.accept().await?.0).await },
                async {
                    client
                        .connect(tokio::net::TcpStream::connect(addr).await?, &client_cfg)
                        .await
                }
            )?;
            assert!(matches!(id, Identity::Account { account: AccountId::Global,
                instance, oidc: None } if instance == "quick"));
            let peer = Certificate::from_peer(client_side.get_ref().1.peer_certificates().unwrap())
                .unwrap();
            assert_eq!(peer.fingerprint(), server.current().fingerprint());
            Ok::<_, anyhow::Error>((server_side, client_side, peer))
        };
        let (mut old, mut original, before) = open().await?;
        // Move just the replacement deadline forward without falsifying the TLS verifier clock.
        let Live::Automatic(live) = &server.live else {
            unreachable!()
        };
        live.write().unwrap().end = OffsetDateTime::now_utc().unix_timestamp() + RENEW;
        server.rotate(OffsetDateTime::now_utc())?;
        let (_, _, after) = open().await?;
        assert_ne!(before.fingerprint(), after.fingerprint());
        old.write_all(b"live").await?;
        let mut buf = [0u8; 4];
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
        auth.load(Path::new("test.toml"), Some(&[7443, 7500]))
            .unwrap();
        let s = Server::new(&cfg).unwrap();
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

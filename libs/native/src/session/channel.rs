//! Channel selection is determined exclusively by local configuration.
//! Each call authenticates a fresh TCP connection before any session messages.
use super::*;
use crate::config::{ClientConfig, Encryption, ServerConfig};
use crate::{scram, tls};
use anyhow::Context;
use tokio::net::TcpStream;
use tokio_rustls::rustls::{pki_types::ServerName, RootCertStore};
use tokio_rustls::TlsConnector;

pub(super) trait Channel: AsyncRead + AsyncWrite + Unpin + Send {
    fn peer_certificate(&self) -> Option<tls::Certificate> { None }
}
impl Channel for TcpStream {}
impl Channel for tokio_rustls::client::TlsStream<TcpStream> {
    fn peer_certificate(&self) -> Option<tls::Certificate> {
        tls::Certificate::from_peer(self.get_ref().1.peer_certificates()?)
    }
}
impl Channel for tokio_rustls::server::TlsStream<TcpStream> {
    fn peer_certificate(&self) -> Option<tls::Certificate> {
        tls::Certificate::from_peer(self.get_ref().1.peer_certificates()?)
    }
}
#[cfg(test)]
impl Channel for tokio::io::DuplexStream {}
pub(super) type Wire = Box<dyn Channel>;

// A plaintext listener has its own protocol marker. Neither side retries
// in the other mode if peer authentication or protocol selection fails.
const SCRAM_PREFACE: &[u8] = b"rfrp/1 SCRAM-SHA-256\n";

pub(super) enum GatewayChannel {
    Token(tls::token::Server),
    Mtls(tls::ServerIdentity),
    Scram,
}

impl GatewayChannel {
    pub(super) fn new(cfg: &ServerConfig) -> Result<(Self, Option<tls::Certificate>)> {
        if let Some(auth) = &cfg.auth {
            let server = tls::token::Server::new(auth, cfg.tls.as_ref())?;
            let cert = server.current();
            return Ok((Self::Token(server), Some(cert)));
        }
        match cfg.transport.encryption {
            Encryption::Required => {
                let files = cfg.tls.as_ref().context("native mTLS requires gateway credentials")?;
                let identity = tls::ServerIdentity::load(files, cfg.gateway_ca_file.as_deref(), cfg.auto_reload_tls)?;
                let cert = identity.certificate;
                Ok((Self::Mtls(identity), Some(cert)))
            }
            Encryption::Off => Ok((Self::Scram, None)),
        }
    }

    pub(super) async fn accept(
        &self,
        mut socket: TcpStream,
        grants: &std::collections::HashMap<String, std::sync::Arc<crate::config::Grant>>,
    ) -> Result<(Wire, String)> {
        match self {
            Self::Token(server) => {
                let (wire, id) = server.accept(socket).await?;
                Ok((Box::new(wire), id))
            }
            Self::Mtls(identity) => {
                let wire = identity.acceptor.accept(socket).await?;
                let identity = tls::peer_fingerprint(wire.get_ref().1)?;
                Ok((Box::new(wire), identity))
            }
            Self::Scram => {
                let mut preface = [0; SCRAM_PREFACE.len()];
                socket.read_exact(&mut preface).await?;
                ensure!(
                    preface == SCRAM_PREFACE,
                    "invalid native plaintext protocol"
                );
                let identity = scram::server(&mut socket, |name| {
                    grants.get(name).and_then(|grant| grant.verifier.as_ref())
                })
                .await?;
                Ok((Box::new(socket), identity))
            }
        }
    }
}

pub(super) enum AgentChannel {
    Token(tls::token::Client),
    Mtls {
        connector: TlsConnector,
        name: ServerName<'static>,
        certificate: tls::Certificate,
    },
    Scram,
}

impl AgentChannel {
    pub(super) fn roots(cfg: &ClientConfig) -> Result<Option<RootCertStore>> {
        ensure!(cfg.services.len() <= super::MAX_SERVICES, "too many services");
        if cfg.auth.is_some() { return Ok(None); }
        match cfg.transport.encryption {
            Encryption::Required => {
                let files = cfg.tls.as_ref().context("native mTLS requires client credentials")?;
                Ok(Some(if cfg.reload_ca_on_reconnect {
                    tls::rotation_roots(&files.ca_file)?
                } else {
                    tls::trust_roots(&files.ca_file)?
                }))
            }
            Encryption::Off => {
                ensure!(cfg.scram.is_some(), "plaintext requires SCRAM credentials");
                Ok(None)
            }
        }
    }

    pub(super) fn new(cfg: &ClientConfig, roots: Option<RootCertStore>) -> Result<Self> {
        if cfg.auth.is_some() { return Ok(Self::Token(tls::token::Client::new(cfg)?)); }
        match cfg.transport.encryption {
            Encryption::Required => {
                let files = cfg.tls.as_ref().context("native mTLS requires client credentials")?;
                let (connector, certificate) = tls::client_identity(files, roots.context("missing trust roots")?)?;
                Ok(Self::Mtls { connector, certificate, name: ServerName::try_from(cfg.server_name.clone())? })
            }
            Encryption::Off => Ok(Self::Scram),
        }
    }

    pub(super) fn certificate(&self) -> Option<tls::Certificate> {
        match self {
            Self::Mtls { certificate, .. } => Some(*certificate),
            Self::Scram | Self::Token(_) => None,
        }
    }

    pub(super) async fn connect(&self, cfg: &ClientConfig) -> Result<Wire> {
        let mut socket = TcpStream::connect(&cfg.server).await?;
        socket.set_nodelay(true)?;
        match self {
            Self::Token(client) => Ok(Box::new(client.connect(socket, cfg).await?)),
            Self::Mtls { connector, name, .. } => {
                let wire = connector.connect(name.clone(), socket).await?;
                tls::check_client_alpn(wire.get_ref().1)?;
                Ok(Box::new(wire))
            }
            Self::Scram => {
                let auth = cfg.scram.as_ref().context("SCRAM credentials missing")?;
                socket.write_all(SCRAM_PREFACE).await?;
                scram::client(&mut socket, &auth.username, &auth.password).await?;
                Ok(Box::new(socket))
            }
        }
    }
}

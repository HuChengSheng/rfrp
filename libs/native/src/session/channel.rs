//! Channel selection is determined exclusively by local configuration.
//! Each physical connection authenticates before session messages.
//! Multiplexed streams inherit their session's authenticated TLS transport.
mod wss;

use super::*;
use crate::config::{ClientConfig, Encryption, Protocol, ServerConfig, Transport};
use crate::diagnostics::Failure;
use rfrp_http::websocket::{self, BoxedIo, TransportIo};
use crate::{scram, tls};
use anyhow::Context;
use tokio::net::TcpStream;
use tokio_rustls::rustls::{pki_types::ServerName, RootCertStore};
use tokio_rustls::TlsConnector;

pub(super) trait Channel: AsyncRead + AsyncWrite + Unpin + Send {
    fn binding(&self, _control: bool) -> Result<work_auth::Material> {
        anyhow::bail!("missing physical work channel binding")
    }
    // A torn frame must never reset the authenticated parent connection.
    fn abort_stream(&mut self) {}
    fn peer_certificate(&self) -> Option<tls::Certificate> { None }
    fn quic(&self) -> Option<&quic::Tunnel> { None }
    fn datagrams(&self) -> Option<quic::Flow> { None }
}
impl Channel for TcpStream {}
impl Channel for BoxedIo {}
impl<S: TransportIo> Channel for tokio_rustls::client::TlsStream<S> {
    fn binding(&self, control: bool) -> Result<work_auth::Material> {
        let state = self.get_ref().1;
        work_auth::Material::export(control, |label| Ok(state.export_keying_material([0;32], label, state.alpn_protocol())?))
    }
    fn peer_certificate(&self) -> Option<tls::Certificate> {
        tls::Certificate::from_peer(self.get_ref().1.peer_certificates()?)
    }
}
impl<S: TransportIo> Channel for tokio_rustls::server::TlsStream<S> {
    fn binding(&self, control: bool) -> Result<work_auth::Material> {
        let state = self.get_ref().1;
        work_auth::Material::export(control, |label| Ok(state.export_keying_material([0;32], label, state.alpn_protocol())?))
    }
    fn peer_certificate(&self) -> Option<tls::Certificate> {
        tls::Certificate::from_peer(self.get_ref().1.peer_certificates()?)
    }
}
#[cfg(test)]
impl Channel for tokio::io::DuplexStream {}
pub(super) type Wire = Box<dyn Channel>;

/// Return the byte inspected while the backend was connecting to the decoder.
struct Peeked(u8, Wire);

impl AsyncRead for Peeked {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>,
                 buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        if self.0 != u8::MAX && buf.remaining() > 0 {
            buf.put_slice(&[self.0]);
            self.0 = u8::MAX;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.1).poll_read(cx, buf)
    }
}
impl AsyncWrite for Peeked {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.1).poll_write(cx, buf)
    }
    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.1).poll_flush(cx)
    }
    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.1).poll_shutdown(cx)
    }
}
impl Channel for Peeked {
    fn abort_stream(&mut self) { self.1.abort_stream(); }
}
pub(super) fn prefixed(wire: Wire, byte: u8) -> Wire {
    Box::new(Peeked(byte, wire))
}

// Arm on transfer. A cancelled or torn QUIC write should not linger
// behind a blocked peer. Successful RESET delivery uses the ordered path.
pub(super) struct WorkWire {
    wire: Wire,
    abort: bool,
}

impl WorkWire {
    pub(super) async fn tcp(
        wire: Wire, tcp: crate::codec::TcpEndpoint, compression: Compression,
        progress: Option<&crate::codec::RelayProgress>, limit: Option<&rfrp_proxy::bandwidth::Limiter>,
        stop: Option<&mut tokio::sync::watch::Receiver<()>>,
    ) -> Result<RelayStats> {
        use crate::codec::{failure, RelayFailure};
        let mut stream = Self { wire, abort: true };
        let result = tcp.transfer(&mut stream.wire, compression, progress, limit, stop).await;
        stream.abort = match &result {
            Ok(_) => false,
            Err(err) => !matches!(failure(err), Some(RelayFailure::Local(_) | RelayFailure::Remote(_))),
        };
        result
    }
}

impl Drop for WorkWire {
    fn drop(&mut self) {
        if self.abort { self.wire.abort_stream(); }
    }
}

fn upgrade(transport: &Transport) -> websocket::Upgrade<'_> {
    websocket::Upgrade { path: transport.path(), origin: None, max_message: 128 * 1024, exact_target: true }
}

// A plaintext listener has its own protocol marker. Neither side retries
// in the other mode if peer authentication or protocol selection fails.
const SCRAM_PREFACE: &[u8] = b"rfrp/1 SCRAM-SHA-256\n";

pub(super) enum GatewayChannel {
    Accounts(tls::auth::Server),
    Mtls(tls::ServerIdentity),
    Scram,
}

impl GatewayChannel {
    // QUIC and WSS change ALPN but use the same current TLS identity,
    // verifier and trust roots as a direct native connection.
    pub(super) fn tls_config(&self) -> Result<tokio_rustls::rustls::ServerConfig> {
        let acceptor = match self {
            Self::Accounts(token) => token.acceptor()?,
            Self::Mtls(identity) => identity.acceptor.clone(),
            Self::Scram => anyhow::bail!("transport requires TLS 1.3"),
        };
        Ok((**acceptor.config()).clone())
    }

    pub(super) fn new(cfg: &ServerConfig) -> Result<(Self, Option<tls::Certificate>)> {
        if cfg.auth.is_some() {
            let server = tls::auth::Server::new(cfg)?;
            let cert = server.current();
            return Ok((Self::Accounts(server), Some(cert)));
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
        socket: TcpStream,
        transport: &Transport,
        grants: &std::collections::HashMap<String, std::sync::Arc<crate::config::Grant>>,
    ) -> Result<(Wire, tls::auth::Identity)> {
        match transport.protocol {
            Protocol::WebSocket => {
                let ws = websocket::accept(socket, upgrade(transport)).await?;
                self.authenticate(ws, grants).await
            }
            Protocol::Wss => wss::accept(self, socket, transport).await,
            Protocol::Tcp => self.authenticate(socket, grants).await,
            Protocol::Quic => anyhow::bail!("QUIC requires a UDP listener"),
        }
    }

    async fn authenticate(
        &self, mut socket: impl Channel + 'static,
        grants: &std::collections::HashMap<String, std::sync::Arc<crate::config::Grant>>,
    ) -> Result<(Wire, tls::auth::Identity)> {
        match self {
            Self::Accounts(server) => {
                let (wire, id) = server.accept(socket).await?;
                Ok((Box::new(wire), id))
            }
            Self::Mtls(identity) => {
                let wire = identity.acceptor.accept(socket).await?;
                let identity = tls::peer_fingerprint(wire.get_ref().1)?;
                Ok((Box::new(wire), tls::auth::Identity::Device(identity)))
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
                Ok((Box::new(socket), tls::auth::Identity::Device(identity)))
            }
        }
    }
}

pub(super) enum AgentChannel {
    Accounts(tls::auth::Client),
    Mtls {
        connector: TlsConnector,
        name: ServerName<'static>,
        certificate: tls::Certificate,
    },
    Scram,
}

impl AgentChannel {
    pub(super) fn tls_config(&self) -> Result<(tokio_rustls::rustls::ClientConfig, &ServerName<'static>)> {
        let (connector, name) = match self {
            Self::Accounts(token) => (&token.connector, &token.name),
            Self::Mtls { connector, name, .. } => (connector, name),
            Self::Scram => anyhow::bail!("transport requires TLS 1.3"),
        };
        Ok(((**connector.config()).clone(), name))
    }

    pub(super) fn roots(cfg: &ClientConfig) -> Result<Option<RootCertStore>> {
        ensure!(cfg.services.len() <= super::MAX_SERVICES, "too many services");
        if cfg.auth.is_some() { return tls::auth::Client::roots(cfg); }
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
        if cfg.auth.is_some() { return Ok(Self::Accounts(tls::auth::Client::new(cfg, roots)?)); }
        match cfg.transport.encryption {
            Encryption::Required => {
                let files = cfg.tls.as_ref().context("native mTLS requires client credentials")?;
                let (connector, certificate) = tls::client_identity(files, roots.context("missing trust roots")?, tls::independent_tcp(cfg))?;
                Ok(Self::Mtls { connector, certificate, name: ServerName::try_from(cfg.server_name.clone())? })
            }
            Encryption::Off => Ok(Self::Scram),
        }
    }

    pub(super) fn certificate(&self) -> Option<tls::Certificate> {
        match self {
            Self::Mtls { certificate, .. } => Some(*certificate),
            Self::Accounts(client) => client.certificate,
            Self::Scram => None,
        }
    }

    pub(super) async fn connect(&self, cfg: &ClientConfig, auth: Option<&work_auth::Client>) -> Result<(Wire, SocketAddr)> {
        let socket = crate::dial::tcp(cfg).await?;
        let address = socket.peer_addr()?;
        if !cfg.dial.proxied() && cfg.transport.protocol == Protocol::Tcp {
            return Ok((self.authenticate(socket, cfg, auth.is_some()).await?, address));
        }
        let io: BoxedIo = if !cfg.dial.proxied() { Box::new(socket) }
            else { cfg.dial.tunnel(socket, cfg).await? };
        let io = match cfg.transport.protocol {
            Protocol::Tcp => io,
            Protocol::WebSocket => websocket::connect(io, &cfg.server, false, upgrade(&cfg.transport))
                .await.map_err(|_| Failure::new("websocket_upgrade",
                    "WebSocket upgrade failed. Check transport.protocol, transport.websocket_path and reverse proxy Upgrade headers"))?,
            Protocol::Wss => return Ok((wss::connect(self, io, cfg, auth.is_some()).await?, address)),
            Protocol::Quic => anyhow::bail!("QUIC requires UDP"),
        };
        let wire = self.authenticate(io, cfg, auth.is_some()).await?;
        if cfg.transport.protocol == Protocol::WebSocket {
            let peer = wire.peer_certificate();
            let binding = if matches!(self,Self::Accounts(_)) {
                Some((auth.is_none(), wire.binding(auth.is_none())?))
            } else { None };
            return Ok((wss::client_stream(Box::new(wire), peer, cfg, binding), address));
        }
        Ok((wire,address))
    }

    async fn authenticate(&self, mut socket: impl Channel + 'static, cfg: &ClientConfig, work: bool) -> Result<Wire> {
        match self {
            Self::Accounts(client) => Ok(Box::new(client.open(socket, cfg, work).await?)),
            Self::Mtls { connector, name, .. } => {
                let wire = connector.connect(name.clone(), socket).await.map_err(|e| Failure::tls(&e, false))?;
                tls::check_client_alpn(wire.get_ref().1).map_err(|_| Failure::new("tls_protocol",
                    "Gateway did not negotiate native mTLS. Check transport.protocol and standalone grants"))?;
                Ok(Box::new(wire))
            }
            Self::Scram => {
                let auth = cfg.scram.as_ref().context("SCRAM credentials missing")?;
                socket.write_all(SCRAM_PREFACE).await?;
                scram::client(&mut socket, &auth.username, &auth.password).await.map_err(|_| Failure::new(
                    "scram_authentication", "SCRAM authentication failed. Check scram.username, password_file and the gateway grant"))?;
                Ok(Box::new(socket))
            }
        }
    }
}

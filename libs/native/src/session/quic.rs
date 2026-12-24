//! Native QUIC. One authenticated connection per login. Stream zero is
//! reserved for control, and every other stream belongs to that same run.
mod packets;
use super::{
    channel::{AgentChannel, Channel, GatewayChannel, Wire},
    *,
};
use crate::{config::ClientConfig, tls::Certificate};
use anyhow::{bail, Context};
use crate::diagnostics::Failure;
pub(super) use packets::Counters;
pub(crate) use packets::{Flow, TAG};
use quinn::{
    crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig},
    Connection, Endpoint,
};
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
};
use tokio::io::ReadBuf;
use tokio_rustls::rustls::pki_types::CertificateDer;

fn transport(server: bool) -> Result<Arc<quinn::TransportConfig>> {
    let mut config = quinn::TransportConfig::default();
    // Reserve only control-stream credit for an unauthenticated peer.
    config
        .max_concurrent_uni_streams(0u32.into())
        .max_concurrent_bidi_streams(u32::from(server).into())
        .stream_receive_window((1024u32 * 1024).into())
        .receive_window(if server {
            65536u32.into()
        } else {
            (16u32 * 1024 * 1024).into()
        })
        .send_window(16 * 1024 * 1024)
        .datagram_send_buffer_size(256 * 1024)
        .datagram_receive_buffer_size(Some(256 * 1024))
        .max_idle_timeout(Some(INACTIVITY.try_into()?));
    Ok(Arc::new(config))
}

// Separate the native QUIC protocol from the TCP and frp application
// protocols. Preserve the native account and standalone mTLS protocols.
fn protocol(tls: &[Vec<u8>]) -> Result<Vec<u8>> {
    let [name] = tls else {
        bail!("expected one native TLS protocol")
    };
    Ok([b"quic/".as_slice(), name.as_slice()].concat())
}

fn server_config(channel: &GatewayChannel) -> Result<quinn::ServerConfig> {
    let mut tls = channel.tls_config()?;
    tls.alpn_protocols = vec![protocol(&tls.alpn_protocols)?];
    tls.max_early_data_size = 0;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(transport(true)?).migration(false);
    Ok(config)
}

// Allow bursts in both directions on sockets we bind ourselves. The kernel
// still sets the upper bound. Leave externally supplied sockets untouched.
#[cfg(target_os = "linux")]
pub(super) fn tune_receive_queue(socket: &impl std::os::fd::AsFd) {
    let socket = socket2::SockRef::from(socket);
    let _ = grow_receive_queue(|| socket.recv_buffer_size(), |n| socket.set_recv_buffer_size(n));
}

#[cfg(target_os = "linux")]
fn grow_receive_queue(
    read: impl Fn() -> io::Result<usize>,
    set: impl FnOnce(usize) -> io::Result<()>,
) -> io::Result<usize> {
    const TARGET: usize = 4 * 1024 * 1024;
    let current = read()?;
    if current >= TARGET {
        return Ok(current);
    }
    // Linux may cap the request and includes bookkeeping in the reported size.
    set(TARGET)?;
    read()
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn receive_queue_respects_existing_settings_and_kernel_limits() {
    use std::cell::Cell;
    let current = Cell::new(212_992);
    let size = grow_receive_queue(|| Ok(current.get()), |n| {
        assert_eq!(n, 4 << 20);
        current.set(1 << 20);
        Ok(())
    }).unwrap();
    assert_eq!(size, 1 << 20);
    assert_eq!(grow_receive_queue(|| Ok(8 << 20), |_| unreachable!()).unwrap(), 8 << 20);
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    assert!(grow_receive_queue(|| Err(denied()), |_| unreachable!()).is_err());
    assert!(grow_receive_queue(|| Ok(1024), |_| Err(denied())).is_err());
}

pub(super) fn endpoint(
    socket: tokio::net::UdpSocket,
    channel: &GatewayChannel,
) -> Result<Endpoint> {
    Ok(Endpoint::new(
        Default::default(),
        Some(server_config(channel)?),
        socket.into_std()?,
        Arc::new(super::gateway::lane::GatewayRuntime),
    )?)
}

fn binding(conn: &Connection) -> Result<[u8; 32]> {
    let mut bytes = [0u8; 32];
    conn.export_keying_material(&mut bytes, mercurio_scram::TLS_EXPORTER_LABEL, &[])
        .map_err(|_| anyhow::anyhow!("QUIC channel binding failed"))?;
    Ok(bytes)
}

pub(super) async fn accept(
    incoming: quinn::Incoming,
    channel: &GatewayChannel,
) -> Result<(Wire, crate::tls::auth::Identity)> {
    // Use the exact credential snapshot selected by the admission gate, even
    // when the endpoint predates a certificate renewal or trust-root reload.
    let conn = incoming
        .accept_with(Arc::new(server_config(channel)?))?
        .await?;
    let pair = conn.accept_bi().await?;
    ensure!(pair.0.id().index() == 0, "expected QUIC control stream");
    let mut control = Tunnel::new(conn).stream(pair);
    let id = match channel {
        GatewayChannel::Accounts(server) => {
            let proof = binding(&control.tunnel.conn)?;
            let cert = control.peer_certificate();
            server.prove(&mut control, Some(proof), cert).await?
        }
        GatewayChannel::Mtls(_) => crate::tls::auth::Identity::Device(hex::encode(
            control
                .peer_certificate()
                .context("missing authenticated QUIC client certificate")?
                .fingerprint(),
        )),
        GatewayChannel::Scram => bail!("QUIC requires TLS 1.3"),
    };
    Ok((Box::new(control), id))
}

#[cfg(not(target_os = "linux"))]
fn client_endpoint(local: SocketAddr) -> io::Result<Endpoint> {
    Endpoint::client(local)
}

#[cfg(target_os = "linux")]
fn client_endpoint(local: SocketAddr) -> io::Result<Endpoint> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(local), Type::DGRAM, Some(Protocol::UDP))?;
    // Match Quinn's best-effort dual-stack client binding.
    if local.is_ipv6() {
        let _ = socket.set_only_v6(false);
    }
    socket.bind(&local.into())?;
    tune_receive_queue(&socket);
    Endpoint::new(Default::default(), None, socket.into(), Arc::new(quinn::TokioRuntime))
}

pub(super) async fn connect(channel: &AgentChannel, cfg: &ClientConfig) -> Result<(Wire, SocketAddr)> {
    let (mut tls, name) = channel.tls_config()?;
    let alpn = protocol(&tls.alpn_protocols)?;
    tls.alpn_protocols = vec![alpn.clone()];
    tls.enable_early_data = false;
    let mut client = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    client.transport_config(transport(false)?);
    let name = name.to_str();
    let peers = crate::dial::addresses(cfg).await?;
    let (endpoint, conn) = rfrp_proxy::candidates::race(peers, |addr| {
        let client = client.clone();
        let name = name.as_ref();
        async move {
            let local = cfg.transport.source_ip.map(|ip| SocketAddr::new(ip.to_canonical(), 0))
                .unwrap_or_else(|| if addr.is_ipv4() {
                    SocketAddr::from(([0; 4], 0))
                } else {
                    SocketAddr::from(([0; 8], 0))
                });
            let endpoint = client_endpoint(local).context(Failure::new("quic_bind",
                "Cannot bind the local QUIC socket. Check transport.source_ip and UDP availability"))?;
            let conn = endpoint.connect_with(client, addr, name)?.await?;
            Ok::<_, anyhow::Error>((endpoint, conn))
        }
    }, || anyhow::anyhow!("no gateway addresses for QUIC")).await
        .map_err(|err| err.downcast_ref::<Failure>().copied().unwrap_or_else(|| {
            Failure::new("quic_handshake", "QUIC handshake failed. Check UDP reachability, transport.source_ip, server_name and TLS credentials")
        }))?;
    // Hold the endpoint driver alive until it has sent the final close.
    // The CLI bounds the total drain time for all instances on shutdown.
    cfg.transport_tasks
        .spawn(async move { endpoint.wait_idle().await });
    let handshake = conn
        .handshake_data()
        .and_then(|data| data.downcast::<HandshakeData>().ok())
        .context("missing QUIC TLS handshake")?;
    ensure!(
        handshake.protocol.as_deref() == Some(&alpn),
        Failure::new("quic_protocol", "Native QUIC protocol mismatch. Check transport.protocol and TLS mode on both peers")
    );
    let pair = conn.open_bi().await?;
    let gateway = conn.remote_address();
    let mut control = Tunnel::new(conn).stream(pair);
    if let AgentChannel::Accounts(token) = channel {
        let proof = binding(&control.tunnel.conn)?;
        token
            .prove(&mut control, cfg, proof)
            .await
            .map_err(|_| if token.oidc.is_some() {
                Failure::new("oidc_handshake", "QUIC OIDC authentication failed. Check auth.name and the credential source")
            } else {
                Failure::new("authentication_failed", "QUIC authentication failed. Check auth.name and account credentials")
            })?;
    }
    Ok((Box::new(control),gateway))
}

#[derive(Clone)]
pub(super) struct Tunnel {
    conn: Connection,
    routes: Arc<packets::Routes>,
    pub(super) stats: Arc<Counters>,
}

impl Tunnel {
    fn new(conn: Connection) -> Self {
        Self {
            conn,
            routes: Arc::default(),
            stats: Arc::default(),
        }
    }

    fn stream(&self, (send, recv): (quinn::SendStream, quinn::RecvStream)) -> Stream {
        Stream {
            tunnel: self.clone(),
            io: tokio::io::join(recv, send),
        }
    }

    pub(super) async fn open(&self) -> Result<Wire> {
        Ok(Box::new(self.stream(self.conn.open_bi().await?)))
    }

    pub(super) async fn closed(&self) {
        self.conn.closed().await;
    }

    pub(super) async fn serve(&self, dispatch: impl Fn(Wire, Message) -> Result<()>) -> Result<()> {
        self.conn.set_receive_window((16u32 * 1024 * 1024).into());
        self.conn
            .set_max_concurrent_bi_streams((mux::STREAMS as u32).into());
        let children = futures::stream::try_unfold(self, |tunnel| async move {
            let pair = tunnel.conn.accept_bi().await?;
            Ok::<_, anyhow::Error>(Some((Box::new(tunnel.stream(pair)) as Wire, tunnel)))
        });
        tokio::select! {
            result = mux::drive_server(children, dispatch) => result,
            result = self.pump() => result,
        }
    }

    pub(super) async fn pump(&self) -> Result<()> {
        loop {
            let packet = self.conn.read_datagram().await?;
            self.routes.deliver(packet, &self.stats);
        }
    }
}

struct Stream {
    tunnel: Tunnel,
    io: tokio::io::Join<quinn::RecvStream, quinn::SendStream>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Child streams (including private relays) may still be held by
        // other tasks. They must never keep the client's login alive.
        let id = self.io.writer().id();
        if id.index() == 0 && self.tunnel.conn.side() == quinn::Side::Client {
            self.tunnel.conn.close(0u8.into(), b"control closed");
        }
    }
}

impl Channel for Stream {
    fn abort_stream(&mut self) {
        if self.io.writer().id().index() != 0 {
            // Transport failure, never an assertion of a remote TCP reset.
            let code = quinn::VarInt::from_u32(1);
            let _ = self.io.writer_mut().reset(code);
            let _ = self.io.reader_mut().stop(code);
        }
    }

    fn peer_certificate(&self) -> Option<Certificate> {
        let chain = self
            .tunnel
            .conn
            .peer_identity()?
            .downcast::<Vec<CertificateDer<'static>>>()
            .ok()?;
        Certificate::from_peer(&chain)
    }

    fn quic(&self) -> Option<&Tunnel> {
        Some(&self.tunnel)
    }

    fn datagrams(&self) -> Option<Flow> {
        let id = self.io.writer().id().index();
        self.tunnel.routes.subscribe(&self.tunnel, id)
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

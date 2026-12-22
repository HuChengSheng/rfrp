//! WSS uses an HTTP/1.1 upgrade inside authenticated TLS. Keep the exact
//! peer leaf and TLS exporter before erasing the WebSocket's IO type.
use super::*;
use anyhow::bail;
use futures::FutureExt;
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
};
use tokio::io::ReadBuf;
use tokio_rustls::{rustls::CommonState, TlsAcceptor};

const HTTP1: &[u8] = b"http/1.1";

struct Stream {
    binding: Option<(bool, work_auth::Material)>,
    socket: Option<BoxedIo>,
    peer: Option<tls::Certificate>,
    tasks: Option<tokio_util::task::TaskTracker>,
}

impl Stream {
    fn io(&mut self) -> &mut BoxedIo {
        self.socket.as_mut().expect("stream exists until drop")
    }
}

// A cancelled client may be idle in read(), including on a pooled or
// multiplexed socket. Flush the WS close (and the inner TLS alert for WS)
// before the runtime exits. Usually no additional task is needed.
impl Drop for Stream {
    fn drop(&mut self) {
        let Some(tasks) = self.tasks.take() else {
            return;
        };
        let Some(mut socket) = self.socket.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if socket.shutdown().now_or_never().is_none() && tasks.len() < MAX_FLOWS {
                tasks.spawn_on(
                    async move {
                        let _ = timeout(Duration::from_millis(500), socket.shutdown()).await;
                    },
                    &handle,
                );
            }
        }
    }
}

pub(super) fn client_stream(
    socket: BoxedIo,
    peer: Option<tls::Certificate>,
    cfg: &ClientConfig,
    binding: Option<(bool, work_auth::Material)>,
) -> Wire {
    Box::new(Stream {
        binding,
        socket: Some(socket),
        peer,
        tasks: Some(cfg.transport_tasks.clone()),
    })
}

impl Channel for Stream {
    fn binding(&self, control: bool) -> Result<work_auth::Material> {
        self.binding.as_ref().filter(|(usage,_)| *usage == control)
            .map(|(_, binding)| binding.clone()).context("incorrect work binding")
    }
    fn peer_certificate(&self) -> Option<tls::Certificate> {
        self.peer
    }
}

fn peer(state: &CommonState) -> Result<Option<tls::Certificate>> {
    ensure!(
        state.alpn_protocol() == Some(HTTP1),
        "WSS requires HTTP/1.1 ALPN"
    );
    Ok(state
        .peer_certificates()
        .and_then(tls::Certificate::from_peer))
}

pub(super) async fn accept(
    channel: &GatewayChannel,
    socket: TcpStream,
    transport: &Transport,
) -> Result<(Wire, crate::tls::auth::Identity)> {
    let mut tls = channel.tls_config()?;
    tls.alpn_protocols = vec![HTTP1.to_vec()];
    let secure = TlsAcceptor::from(Arc::new(tls)).accept(socket).await?;
    let state = secure.get_ref().1;
    let cert = peer(state)?;
    let material = |control| work_auth::Material::export(control, |label| Ok(state.export_keying_material([0;32], label, Some(HTTP1))?));
    let bindings = (material(true)?, material(false)?);
    let binding =
        state.export_keying_material([0; 32], mercurio_scram::TLS_EXPORTER_LABEL, Some(&[]))?;
    let mut ws = websocket::accept(secure, upgrade(transport)).await?;
    let identity = match channel {
        GatewayChannel::Accounts(token) => token.prove(&mut ws, Some(binding), cert).await?,
        GatewayChannel::Mtls(_) => crate::tls::auth::Identity::Device(hex::encode(
            cert.context("missing authenticated client leaf")?
                .fingerprint(),
        )),
        GatewayChannel::Scram => bail!("WSS requires TLS 1.3"),
    };
    let key = if matches!(identity, tls::auth::Identity::Work(_)) { (false,bindings.1) } else { (true,bindings.0) };
    Ok((
        Box::new(Stream {
            binding: Some(key),
            socket: Some(ws),
            peer: cert,
            tasks: None,
        }),
        identity,
    ))
}

pub(super) async fn connect(
    channel: &AgentChannel,
    socket: BoxedIo,
    cfg: &ClientConfig,
    work: bool,
) -> Result<Wire> {
    let (mut tls, name) = channel.tls_config()?;
    tls.alpn_protocols = vec![HTTP1.to_vec()];
    let secure = TlsConnector::from(Arc::new(tls))
        .connect(name.clone(), socket)
        .await
        .map_err(|e| Failure::tls(&e, true))?;
    let state = secure.get_ref().1;
    let cert =
        peer(state).map_err(|_| {
            Failure::new("tls_protocol",
        "WSS requires HTTP/1.1 ALPN. Check transport.protocol and reverse proxy TLS settings")
        })?;
    let binding =
        state.export_keying_material([0; 32], mercurio_scram::TLS_EXPORTER_LABEL, Some(&[]))?;
    let key = work_auth::Material::export(!work, |label| Ok(state.export_keying_material([0;32], label, Some(HTTP1))?))?;
    let mut ws =
        websocket::connect(secure, &cfg.server, true, upgrade(&cfg.transport))
            .await
            .map_err(|_| {
                Failure::new("wss_upgrade",
            "WSS upgrade failed. Check transport.websocket_path and HTTP/1.1 Upgrade support")
            })?;
    if work {
        return Ok(client_stream(ws, cert, cfg, Some((false,key))));
    }
    if let AgentChannel::Accounts(token) = channel {
        token.prove(&mut ws, cfg, binding).await.map_err(|_| {
            if token.oidc.is_some() {
                Failure::new(
                    "oidc_handshake",
                    "WSS OIDC authentication failed. Check auth.name and the credential source",
                )
            } else {
                Failure::new(
                    "authentication_failed",
                    "WSS authentication failed. Check auth.name and account credentials",
                )
            }
        })?;
    }
    Ok(client_stream(ws, cert, cfg, Some((!work,key))))
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(self.io()).poll_read(cx, buf)
    }
}
impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.io()).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.io()).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.io()).poll_shutdown(cx)
    }
}

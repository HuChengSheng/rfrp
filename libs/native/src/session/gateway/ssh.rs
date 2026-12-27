//! SSH is a provider of raw byte streams, not a second routing engine.
//! The gateway owns the selector table, ACLs, public sockets and route slots.
use super::{
    private,
    routes::{Listener, Visitor},
    *,
};
use crate::ingress::Stream as Inbound;
use futures::Stream;
use rfrp_proxy::bandwidth::{Limited, Limiter};
use std::{
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

#[derive(Clone)]
pub struct SshRoutes {
    config: Arc<ServerConfig>,
    registry: Registry,
    private: Arc<private::Directory>,
}

impl SshRoutes {
    pub(super) fn new(server: &PreparedServer) -> Self {
        Self {
            config: server.config.clone(),
            registry: server.registry.clone(),
            private: server.private.clone(),
        }
    }

    /// A named selector must never fall through to a dedicated TCP bind.
    pub async fn bind(&self, owner: &str, host: &str, selector: u16) -> Result<SshBinding> {
        let settings = self.config.ssh.as_ref().context("SSH disabled")?;
        let user = owner
            .strip_prefix("ssh:")
            .and_then(|name| settings.users.iter().find(|u| u.name == name))
            .context("unknown SSH identity")?;
        if let Some((name, kind, port)) = user.destination(selector) {
            ensure!(
                matches!(host, "localhost" | "127.0.0.1" | "::1"),
                "named SSH requests require loopback"
            );
            let listener = match kind {
                ServiceKind::Ptcp => {
                    Listener::Private(self.private.subscribe(owner, name, kind, false)?)
                }
                ServiceKind::Http | ServiceKind::Https | ServiceKind::Tcpmux | ServiceKind::Tcp => {
                    Listener::Web(self.registry.ingress().subscribe(owner, name, port, kind)?)
                }
                _ => bail!("unsupported SSH route"),
            };
            return Ok(SshBinding {
                name: name.into(),
                listener,
                limiter: self.config.port_limiter(port),
            });
        }
        ensure!(matches_bind(host, user.bind), "SSH bind address denied");
        for &port in &user.ports {
            // SSH dynamic allocations must be unprivileged. An explicitly
            // requested low port is still eligible when the user owns it.
            if (selector == 0 && port < 1024) || (selector != 0 && selector != port) {
                continue;
            }
            if let Ok(listener) = Listener::direct(user.bind, port, ServiceKind::Tcp).await {
                return Ok(SshBinding {
                    name: format!("{owner}-{port}"),
                    listener,
                    limiter: self.config.port_limiter(port),
                });
            }
        }
        bail!("SSH port unavailable or denied")
    }
}

fn matches_bind(host: &str, bind: std::net::IpAddr) -> bool {
    match host {
        "localhost" => bind.is_loopback(),
        "" | "*" => bind.is_unspecified(),
        _ => host.parse::<std::net::IpAddr>() == Ok(bind),
    }
}

pub struct SshBinding {
    name: String,
    listener: Listener,
    limiter: Option<Limiter>,
}

impl SshBinding {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn bind_ip(&self) -> Option<std::net::IpAddr> {
        if let Listener::Tcp(tcp) = &self.listener {
            tcp.socket().local_addr().ok().map(|a| a.ip())
        } else {
            None
        }
    }
    pub fn kind(&self) -> ServiceKind {
        self.listener.kind()
    }
    pub fn port(&self) -> Option<u16> {
        let port = self.listener.port();
        (port != 0).then_some(port)
    }
    pub fn web(&self) -> Option<(&[String], RouteStatus)> {
        if let Listener::Web(web) = &self.listener {
            Some((&web.hosts, web.status.clone()))
        } else {
            None
        }
    }
    pub fn publish(&mut self) {
        match &mut self.listener {
            Listener::Private(sub) => sub.publish(),
            Listener::Web(web) => web.publish(),
            Listener::Tcp(_) => {}
            _ => unreachable!("only TCP streams can use SSH"),
        }
    }
}

impl Stream for SshBinding {
    type Item = std::io::Result<SshRequest>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let next = std::task::ready!(self.listener.poll_visitor(cx));
        Poll::Ready(next.map(|result| {
            result.map(|(visitor, peer, load)| SshRequest {
                visitor,
                peer,
                limit: self.limiter.clone(),
                _load: load,
            })
        }))
    }
}

pub struct SshRequest {
    visitor: Visitor,
    peer: SocketAddr,
    limit: Option<Limiter>,
    _load: Option<crate::ingress::Load>,
}

impl SshRequest {
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }
    pub fn visitor(&self) -> Option<&str> {
        if let Visitor::Private(req) = &self.visitor {
            Some(req.visitor())
        } else {
            None
        }
    }
    pub fn access_compression(&self) -> Option<Compression> {
        match &self.visitor {
            Visitor::Private(req) => Some(req.compression()),
            _ => None,
        }
    }
    pub fn probe(&self) -> bool {
        matches!(
            self.visitor,
            Visitor::Web(
                Inbound::TcpProbe { .. } | Inbound::Http { probe: true, .. },
                _
            )
        )
    }
    pub fn refused(&self) -> bool {
        matches!(&self.visitor,Visitor::Private(req) if req.requires_unavailable_path())
    }
    pub async fn relay<S>(
        self,
        open: impl std::future::Future<Output = Result<S>>,
        progress: &codec::RelayProgress,
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let _load = self._load;
        let stream = match self.visitor {
            Visitor::Private(req) => return req.ssh(open, progress).await,
            Visitor::Web(
                Inbound::TcpProbe {
                    mut reply,
                    timeout_ms,
                },
                _,
            ) => {
                let ok = tokio::select! {
                    biased;
                    _ = reply.closed() => return Ok(()),
                    result = timeout(Duration::from_millis(timeout_ms), open) => matches!(result, Ok(Ok(_))),
                };
                let _ = reply.send(ok);
                return Ok(());
            }
            Visitor::Web(stream, _) => stream,
            Visitor::Tcp(socket) => {
                socket.set_nodelay(true)?;
                Inbound::Tcp(socket)
            }
            _ => bail!("unexpected SSH route"),
        };
        if let Inbound::Http { cancel, .. } = &stream {
            let cancel = cancel.clone();
            return tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(()),
                result = Self::forward_web(self.limit, stream, open, progress) => result,
            };
        }
        Self::forward_web(self.limit, stream, open, progress).await
    }

    async fn forward_web<S>(
        limit: Option<Limiter>,
        stream: Inbound,
        open: impl std::future::Future<Output = Result<S>>,
        progress: &codec::RelayProgress,
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let work = open.await?;
        if let Some(limit) = limit {
            relay_web(
                stream,
                Limited::new(work.compat(), &limit).compat(),
                progress,
            )
            .await
        } else {
            relay_web(stream, work, progress).await
        }
    }
}

async fn relay_web(
    stream: Inbound,
    work: impl AsyncRead + AsyncWrite + Unpin,
    progress: &codec::RelayProgress,
) -> Result<()> {
    match stream {
        Inbound::Tcp(socket) => codec::relay_tcp(socket, work, progress, 32768, 32768).await,
        Inbound::Http { socket, .. } => {
            codec::relay_tcp(socket, work, progress, 32768, 32768).await
        }
        Inbound::Connect(pending) => {
            codec::relay_tcp(pending.accept().await?, work, progress, 32768, 32768).await
        }
        Inbound::Tls(socket, prefix) => {
            let (read, write) = socket.into_split();
            let source = tokio::io::join(std::io::Cursor::new(prefix).chain(read), write);
            codec::relay_tcp(source, work, progress, 32768, 32768).await
        }
        Inbound::TcpProbe { .. } => {
            unreachable!("probe handled before forwarding")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn a_cancelled_probe_does_not_wait_for_an_ssh_channel() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let (reply, mut answer) = tokio::sync::oneshot::channel();
        let http = Inbound::Http {
            current_peer: None,
            socket: tokio::io::duplex(64).0,
            cancel: cancel.clone(),
            probe: true,
        };
        let tcp = Inbound::TcpProbe {
            reply,
            timeout_ms: 10000,
        };
        for (stream, kind) in [(tcp, ServiceKind::Tcp), (http, ServiceKind::Http)] {
            let request = SshRequest {
                visitor: Visitor::Web(stream, kind),
                peer: "127.0.0.1:0".parse().unwrap(),
                limit: None,
                _load: None,
            };
            let progress = codec::RelayProgress::default();
            let open = std::future::pending::<Result<tokio::io::DuplexStream>>();
            let task = request.relay(open, &progress);
            tokio::pin!(task);
            assert!(futures::poll!(&mut task).is_pending());
            if kind.is_tcp() {
                answer.close();
            } else {
                cancel.cancel();
            }
            assert!(matches!(futures::poll!(task), Poll::Ready(Ok(()))));
        }
    }

    #[test]
    fn never_widen_loopback_or_narrow_an_explicit_wildcard() {
        let local = "127.0.0.1".parse().unwrap();
        let public = "0.0.0.0".parse().unwrap();
        assert!(matches_bind("localhost", local));
        assert!(matches_bind("127.0.0.1", local));
        assert!(!matches_bind("", local));
        assert!(!matches_bind("0.0.0.0", local));
        assert!(!matches_bind("localhost", public));
        assert!(matches_bind("", public));
        assert!(!matches_bind("example.net", public));
    }
}

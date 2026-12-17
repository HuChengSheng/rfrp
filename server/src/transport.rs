//! Route non-multiplexed TLS sockets to the control session that owns their run ID.
use anyhow::{ensure, Context, Result};
use frp_wire::websocket::{self, BoxedIo, TransportIo};
use frp_wire::session::First;
use rfrp_native::tls::Certificate;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{mpsc, watch},
};
use tokio_rustls::TlsAcceptor;
use tokio_util::compat::Compat;

pub type Stream = futures::future::Either<yamux::Stream, Compat<BoxedIo>>;
pub type Addresses = (SocketAddr, SocketAddr);

// Classify the control link from the accepted socket and framing layers.
// Neither the login payload nor plugin-supplied metadata chooses this value.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Protocol {
    Tcp,
    WebSocket,
    Wss,
    Kcp,
    Quic,
    Virtual,
    Ssh,
}

impl Protocol {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::WebSocket => "websocket",
            Self::Wss => "wss",
            Self::Kcp => "kcp",
            Self::Quic => "quic",
            Self::Virtual => "virtual",
            Self::Ssh => "ssh",
        }
    }
}

pub(crate) fn valid_protocol(value: &str) -> bool {
    use Protocol::*;
    [Tcp, WebSocket, Wss, Kcp, Quic, Virtual, Ssh].iter().any(|p| p.as_str() == value)
}

#[derive(Clone)]
pub(crate) struct Ingress {
    protocol: Protocol,
    tls: bool,
    multiplexed: bool,
    pub(crate) certificate: Option<Certificate>,
    pub(crate) keepalive: Option<frp_wire::mux_keepalive::Observer>,
}

impl Ingress {
    pub(crate) fn encrypted(&self) -> bool { self.tls }

    pub(crate) fn tcp_tls_mux(&self) -> bool {
        self.protocol == Protocol::Tcp && self.tls && self.multiplexed
    }

    pub(crate) fn independent_tcp_tls(&self) -> bool {
        self.protocol == Protocol::Tcp && self.tls && !self.multiplexed
    }

    pub(crate) fn quic(conn: &quinn::Connection) -> Self {
        use tokio_rustls::rustls::pki_types::CertificateDer;
        let certificate = conn.peer_identity()
            .and_then(|identity| identity.downcast::<Vec<CertificateDer<'static>>>().ok())
            .and_then(|chain| Certificate::from_peer(&chain));
        Self { protocol: Protocol::Quic, tls: true, multiplexed: true, certificate, keepalive: None }
    }

    pub(crate) fn stream(protocol: Protocol, security: Security, multiplexed: bool) -> Self {
        Self { protocol, tls: matches!(security, Security::Tls(_)), multiplexed, certificate: None, keepalive: None }
    }

    pub(crate) fn annotate(&self, row: &mut serde_json::Value) {
        row["transport_protocol"] = self.protocol.as_str().into();
        row["transport_tls"] = self.tls.into();
        row["multiplexed"] = self.multiplexed.into();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Plain,
    Tls(Option<[u8; 32]>),
}

pub async fn accept(
    socket: impl TransportIo + 'static,
    acceptor: &TlsAcceptor,
    tls_required: bool,
    carrier: Protocol,
) -> Result<(BoxedIo, Security, Protocol, Option<Certificate>)> {
    let mut front = BufReader::new(socket);
    if front.fill_buf().await?.first() == Some(&b'G') {
        // frpc's "websocket" dialect negotiates its optional TLS inside the binary stream.
        let ws = websocket::accept(front).await?;
        let protocol = if carrier == Protocol::Tcp { Protocol::WebSocket } else { carrier };
        layers(BufReader::new(ws), acceptor, tls_required, false, protocol).await
    } else {
        layers(front, acceptor, tls_required, true, carrier).await
    }
}

async fn layers<S: TransportIo + 'static>(
    mut input: BufReader<S>,
    acceptor: &TlsAcceptor,
    tls_required: bool,
    detect_wss: bool,
    mut protocol: Protocol,
) -> Result<(BoxedIo, Security, Protocol, Option<Certificate>)> {
    match input
        .fill_buf()
        .await?
        .first()
        .copied()
        .context("empty frp transport")?
    {
        0x16 => {}
        0x17 => input.consume(1), // optional frp TLS marker before ClientHello
        _ => {
            ensure!(!tls_required, "TLS is required by the gateway");
            return Ok((Box::new(input), Security::Plain, protocol, None));
        }
    }
    let tls = acceptor.accept(input).await?;
    let certificate = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(Certificate::from_peer);
    let leaf = certificate.as_ref().map(Certificate::fingerprint);
    let io: BoxedIo = if detect_wss {
        let mut secure = BufReader::new(tls);
        if secure.fill_buf().await?.first() == Some(&b'G') {
            if protocol == Protocol::Tcp { protocol = Protocol::Wss; }
            websocket::accept(secure).await?
        } else {
            Box::new(secure)
        }
    } else {
        Box::new(tls)
    };
    Ok((io, Security::Tls(leaf), protocol, certificate))
}

pub struct Inbound {
    pub stream: Stream,
    pub first: Option<First>,
    pub addresses: Addresses,
}

/// Give the receiver a chance to admit a burst without blocking the yamux
/// driver on a send. Existing flows need the same driver to make progress.
pub(crate) async fn dispatch(tx: &mpsc::Sender<Inbound>, item: Inbound) -> Result<()> {
    use mpsc::error::TrySendError;
    match tx.try_send(item) {
        Ok(()) => {}
        Err(TrySendError::Closed(_)) => anyhow::bail!("control session closed"),
        Err(TrySendError::Full(item)) => {
            tokio::task::yield_now().await;
            // Drop only the excess stream. Never tear down the control
            // connection and all previously assigned streams on queue pressure.
            if let Err(TrySendError::Closed(_)) = tx.try_send(item) {
                anyhow::bail!("control session closed");
            }
        }
    }
    Ok(())
}

impl Inbound {
    pub async fn read_first(&mut self) -> Result<First> {
        match self.first.take() {
            Some(frame) => Ok(frame),
            None => frp_wire::session::first(&mut self.stream).await,
        }
    }
}

#[derive(Default, Clone)]
pub struct DirectSessions(Arc<Mutex<HashMap<String, Destination>>>);

struct Destination {
    session: DirectSession,
    ready: watch::Receiver<bool>,
}

pub struct DirectSession {
    pub sender: mpsc::Sender<Inbound>,
    pub security: Security,
}

pub struct Lease {
    registry: DirectSessions,
    run: String,
    ready: watch::Sender<bool>,
}

impl Lease {
    pub(crate) fn activate(&self) {
        self.ready.send_replace(true);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.registry.0.lock().unwrap().remove(&self.run);
    }
}

impl DirectSessions {
    pub fn insert(&self, run: &str, session: DirectSession) -> Result<Lease> {
        let mut entries = self.0.lock().unwrap();
        ensure!(
            !entries.contains_key(run),
            "control session is already registered"
        );
        let (ready, pending) = watch::channel(false);
        entries.insert(run.to_owned(), Destination { session, ready: pending });
        Ok(Lease {
            registry: self.clone(),
            run: run.to_owned(),
            ready,
        })
    }

    pub async fn route(&self, run: &str, security: Security) -> Result<mpsc::OwnedPermit<Inbound>> {
        // A socket can arrive after the client has seen LoginResp but before
        // our flush returns. Reserve a bounded slot on that exact generation.
        let (permit, mut ready) = {
            let entries = self.0.lock().unwrap();
            let target = entries.get(run).context("no active control session for run ID")?;
            ensure!(
                target.session.security == security,
                "connection TLS identity does not match control session"
            );
            let permit = target.session.sender.clone().try_reserve_owned()
                .map_err(|_| anyhow::anyhow!("control session unavailable"))?;
            (permit, target.ready.clone())
        };
        ready.wait_for(|active| *active).await.context("control login failed")?;
        Ok(permit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_no_mux_overflow_drops_only_excess_stream_and_preserves_order() {
        use tokio_util::compat::TokioAsyncReadCompatExt;
        let (tx, mut rx) = mpsc::channel(1);
        let inbound = |port| {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let (peer, socket) = tokio::io::duplex(8);
            let io: BoxedIo = Box::new(socket);
            (Inbound { stream: Stream::Right(io.compat()), first: None, addresses: (addr, addr) }, peer)
        };
        let (first, _a) = inbound(7001);
        let (second, mut b) = inbound(7002);
        let (third, _c) = inbound(7003);
        dispatch(&tx, first).await.unwrap();
        dispatch(&tx, second).await.unwrap();
        let mut byte = [0; 1];
        assert_eq!(tokio::io::AsyncReadExt::read(&mut b, &mut byte).await.unwrap(), 0);
        assert_eq!(rx.recv().await.unwrap().addresses.0.port(), 7001);
        dispatch(&tx, third).await.unwrap();
        assert_eq!(rx.recv().await.unwrap().addresses.0.port(), 7003);
        drop(rx);
        assert!(dispatch(&tx, inbound(7004).0).await.is_err());
    }

    #[test]
    fn tcp_no_mux_session_budgets_are_bounded_even_for_large_configurations() {
        use frp_wire::session::capacity::*;
        assert_eq!(MAX_PREWARM, 373);
        assert_eq!(work_tasks(1), 256);
        assert_eq!(mux_streams(5), 512);
        assert_eq!(work_tasks(usize::MAX), 511);
        assert_eq!(mux_streams(usize::MAX), 640);
        for target in 0..=MAX_PREWARM {
            assert!(work_tasks(target) >= target + EXTRA_IDLE + ACTIVE_WORK);
            assert!(mux_streams(target) > work_tasks(target) + ACTIVE_VISITORS);
        }
    }

    #[tokio::test]
    async fn tcp_no_mux_binds_tls_identity_queue_capacity_and_control_lifetime() {
        let registry = DirectSessions::default();
        let cert = Security::Tls(Some([1u8; 32]));
        let (sender, old_control) = mpsc::channel(1);
        let registration = registry
            .insert(
                "run",
                DirectSession {
                    sender,
                    security: cert,
                },
            )
            .unwrap();
        assert!(registry.route("unknown", cert).await.is_err());
        assert!(registry.route("run", Security::Plain).await.is_err());
        assert!(registry.route("run", Security::Tls(None)).await.is_err());
        assert!(registry.route("run", Security::Tls(Some([2; 32]))).await.is_err());
        let mut early = Box::pin(registry.route("run", cert));
        assert!(futures::poll!(&mut early).is_pending());
        assert!(registry.route("run", cert).await.is_err());
        registration.activate();
        let queued = early.await.unwrap();
        assert!(registry.route("run", cert).await.is_err());
        drop(registration);
        assert!(registry.route("run", cert).await.is_err());
        drop(old_control);
        let (sender, _new_control) = mpsc::channel(1);
        let new = registry
            .insert(
                "run",
                DirectSession {
                    sender,
                    security: Security::Tls(None),
                },
            )
            .unwrap();
        new.activate();
        assert!(registry.route("run", cert).await.is_err());
        // The old reservation cannot consume capacity in the new session.
        assert!(registry.route("run", Security::Plain).await.is_err());
        assert!(registry.route("run", Security::Tls(None)).await.is_ok());
        drop(queued);
    }
}

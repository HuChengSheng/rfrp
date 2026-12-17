use super::quic_timing;
use super::{
    ensure, timeout, Context, Options, Result, SocketAddr, UdpSocket, ALPN, HANDSHAKE_TIMEOUT,
};
pub(super) use s2n_quic::Connection;

pub(super) fn close_cause(conn: &Connection, error: Option<&anyhow::Error>) -> &'static str {
    if conn
        .query_event_context(|ctx: &quic_events::Close| ctx.idle)
        .unwrap_or(false)
        || matches!(
            error.and_then(|e| e.downcast_ref::<s2n_quic::connection::Error>()),
            Some(s2n_quic::connection::Error::IdleTimerExpired { .. })
        )
    {
        "quic_idle_timeout"
    } else if error.is_some() {
        "quic_error"
    } else {
        "quic_closed"
    }
}

pub(super) fn revoke(conn: Connection) {
    conn.close(0u32.into());
}

// s2n maps an expired idle timer to a normal end of the incoming stream
// list. Record the precise event on this connection, never on the listener.
mod quic_events {
    use s2n_quic::provider::event::{events, Subscriber};

    pub(super) struct Monitor;
    pub(super) struct Close {
        pub(super) idle: bool,
    }

    impl Subscriber for Monitor {
        type ConnectionContext = Close;

        fn create_connection_context(
            &mut self,
            _: &events::ConnectionMeta,
            _: &events::ConnectionInfo,
        ) -> Close {
            Close { idle: false }
        }

        fn on_connection_closed(
            &mut self,
            ctx: &mut Close,
            _: &events::ConnectionMeta,
            event: &events::ConnectionClosed,
        ) {
            ctx.idle = matches!(
                event.error,
                s2n_quic::connection::Error::IdleTimerExpired { .. }
            );
        }
    }
}

// Official frpc 0.72.0 sends the UDP endpoint (including the port) as SNI.
// s2n-tls accepts this on the dedicated single-certificate XTCP listener.
pub(super) async fn accept_peer(
    udp: UdpSocket,
    peer: SocketAddr,
    options: Options,
    seconds: Option<u32>,
) -> Result<s2n_quic::Connection> {
    use s2n_quic::provider::{io::tokio::Builder, tls::default::Server};
    udp.connect(peer).await?;
    let io = Builder::default()
        .with_rx_socket(udp.into_std()?)?
        .build()?;
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let tls = Server::builder()
        .with_application_protocols([ALPN])?
        .with_certificate(
            cert.cert.pem().as_str(),
            cert.key_pair.serialize_pem().as_str(),
        )?
        .build()?;
    let (idle, ping) = quic_timing(options, seconds);
    let mut limits = s2n_quic::provider::limits::Limits::default()
        .with_max_idle_timeout(idle)?
        .with_max_open_remote_bidirectional_streams(options.streams())?;
    if let Some(interval) = ping {
        limits = limits.with_max_keep_alive_period(interval)?;
    }
    let mut server = s2n_quic::Server::builder()
        .with_event(quic_events::Monitor)?
        .with_limits(limits)?
        .with_io(io)?
        .with_tls(tls)?
        .start()
        .map_err(|error| anyhow::anyhow!("start XTCP QUIC server: {error}"))?;
    let mut conn = timeout(HANDSHAKE_TIMEOUT, server.accept())
        .await?
        .context("XTCP listener stopped")?;
    ensure!(conn.remote_addr()? == peer, "unexpected XTCP peer");
    conn.keep_alive(ping.is_some())?;
    Ok(conn)
}

pub(super) async fn peer_stream(
    conn: &mut s2n_quic::Connection,
) -> Result<Option<s2n_quic::stream::BidirectionalStream>> {
    Ok(conn.accept_bidirectional_stream().await?)
}

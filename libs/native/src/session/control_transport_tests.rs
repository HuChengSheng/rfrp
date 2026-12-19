use super::{
    channel::{AgentChannel, GatewayChannel, Wire},
    *,
};
use crate::config::{ClientConfig, Protocol, ServerConfig};
use std::path::Path;
use tokio::{
    net::{TcpListener, UdpSocket},
    task::JoinSet,
};

const BODY: usize = 65_536;

fn channels(
    addr: SocketAddr,
    protocol: Protocol,
) -> Result<(GatewayChannel, ServerConfig, AgentChannel, ClientConfig)> {
    let settings = format!(
        "[transport]\nprotocol='{}'\n[auth]\nmethod='token'\ntoken='{}'",
        protocol.name(),
        *crate::token::generate()?
    );
    let server = ServerConfig::parse(Path::new("rfrps.toml"), &settings)?;
    let client = ClientConfig::parse(
        Path::new("rfrpc.toml"),
        &format!("server='{addr}'\nclient_id='frame-test'\n{settings}"),
    )?;
    let gateway = GatewayChannel::new(&server)?.0;
    let agent = AgentChannel::new(&client, None)?;
    Ok((gateway, server, agent, client))
}

fn full_body() -> Result<String> {
    let empty = Message::Denied {
        reason: String::new(),
    };
    let overhead = serde_json::to_vec(&empty)?.len();
    Ok("x".repeat(BODY - overhead))
}

async fn transmit(wire: &mut Wire) -> Result<()> {
    let frame = encode_control(&Message::Denied {
        reason: full_body()?,
    })?;
    assert_eq!(frame.len(), BODY + 4);
    write_control(wire, &frame).await?;
    send(wire, &Message::Ping {}).await
}

async fn verify(mut wire: Wire) -> Result<()> {
    let Message::Denied { reason } = recv(&mut wire).await? else {
        anyhow::bail!("expected full-size control frame");
    };
    assert!(reason == full_body()?);
    assert!(matches!(
        next_control(&mut wire).await?,
        Some(Message::Ping {})
    ));
    Ok(())
}

async fn exchange(mut tx: Wire, rx: Wire) -> Result<()> {
    tokio::try_join!(transmit(&mut tx), verify(rx))?;
    Ok(())
}

#[tokio::test]
async fn quic_initial_window() -> Result<()> {
    timeout(DEADLINE, async {
        let socket = UdpSocket::bind("127.0.0.1:0").await?;
        let (gateway, _, agent, cfg) = channels(socket.local_addr()?, Protocol::Quic)?;
        let endpoint = quic::endpoint(socket, &gateway)?;
        let accept = async { quic::accept(endpoint.accept().await.unwrap(), &gateway).await };
        let ((rx, _), (tx, _)) = tokio::try_join!(accept, quic::connect(&agent, &cfg))?;
        // Send into the initial 64 KiB connection window, before Tunnel::serve.
        exchange(tx, rx).await
    })
    .await?
}

async fn tcp(protocol: Protocol) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (gateway, server, agent, client) = channels(listener.local_addr()?, protocol)?;
    let accept = async {
        let (socket, _) = listener.accept().await?;
        gateway
            .accept(socket, &server.transport, &Default::default())
            .await
    };
    let ((rx, _), (tx, _)) = tokio::try_join!(accept, agent.connect(&client))?;
    if protocol.websocket() {
        return exchange(tx, rx).await;
    }
    let sender = async {
        let mut tasks = JoinSet::new();
        let (mut control, _opener) = mux::client(tx, &mut tasks).await?;
        transmit(&mut control).await?;
        // Keep the driver alive until the gateway consumes both frames.
        std::future::pending().await
    };
    tokio::select! {
        result = sender => result,
        result = mux::server(rx, verify, |_, _| panic!("unexpected child stream")) => result,
    }
}

#[tokio::test]
async fn websocket() -> Result<()> {
    timeout(DEADLINE, tcp(Protocol::WebSocket)).await?
}

#[tokio::test]
async fn wss() -> Result<()> {
    timeout(DEADLINE, tcp(Protocol::Wss)).await?
}

#[tokio::test]
async fn yamux_control_stream() -> Result<()> {
    timeout(DEADLINE, tcp(Protocol::Tcp)).await?
}

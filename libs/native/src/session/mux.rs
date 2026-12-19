//! Upgrade an authenticated native session after Ready. The first stream
//! carries control. All later streams are opened by this same client.
use super::{
    channel::{Channel, Wire},
    *,
};
use anyhow::{bail, Context};
use futures::{stream::FuturesUnordered, StreamExt};
use std::future::poll_fn;
use std::task::Poll;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use yamux::{Config, Connection, Mode};

type Carrier = Connection<Compat<Wire>>;
type Stream = Compat<yamux::Stream>;
impl Channel for Stream {}

// Provider and private visitor slots are independent. Leave room for
// standby replacement, the control stream and streams awaiting cleanup.
pub(super) const STREAMS: usize = MAX_FLOWS * 2 + crate::config::MAX_POOL_COUNT * 2 + 16;
const PENDING: usize = MAX_FLOWS * 2 + crate::config::MAX_POOL_COUNT;

fn carrier(wire: Wire, mode: Mode) -> Carrier {
    let mut config = Config::default();
    config.set_max_num_streams(STREAMS);
    let credit = STREAMS * yamux::DEFAULT_CREDIT as usize;
    config.set_max_connection_receive_window(Some(credit + 8 * 1024 * 1024));
    Connection::new(wire.compat(), config, mode)
}

pub(super) struct Opener(mpsc::Sender<oneshot::Sender<yamux::Stream>>);

impl Opener {
    pub(super) async fn open(&self) -> Result<Wire> {
        let (send, receive) = oneshot::channel();
        self.0
            .send(send)
            .await
            .map_err(|_| anyhow::anyhow!("multiplexer stopped"))?;
        Ok(Box::new(
            receive.await.context("stream request cancelled")?.compat(),
        ))
    }
}

// The driver belongs to the session. Dropping the JoinSet also cancels
// the underlying connection, even if some work tasks still hold openers.
pub(super) async fn client(wire: Wire, tasks: &mut JoinSet<Result<()>>) -> Result<(Wire, Opener)> {
    let mut conn = carrier(wire, Mode::Client);
    let mut control: Wire = Box::new(poll_fn(|cx| conn.poll_new_outbound(cx)).await?.compat());
    let (tx, rx) = mpsc::channel(PENDING);
    tasks.spawn(drive_client(conn, rx));
    // Sending the first frame makes the control stream visible to the
    // gateway before any standby stream can race it.
    send(&mut control, &Message::Ping {}).await?;
    ensure!(
        matches!(recv(&mut control).await?, Message::Pong {}),
        "invalid multiplex handshake"
    );
    Ok((control, Opener(tx)))
}

async fn drive_client(
    mut conn: Carrier,
    mut requests: mpsc::Receiver<oneshot::Sender<yamux::Stream>>,
) -> Result<()> {
    let mut waiting = None;
    poll_fn(|cx| {
        // Progress window updates and queued data even if opening another
        // stream has to wait for the peer's acknowledgement.
        match conn.poll_next_inbound(cx) {
            Poll::Ready(Some(Ok(_))) => {
                return Poll::Ready(Err(anyhow::anyhow!("unexpected gateway stream")))
            }
            Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e.into())),
            Poll::Ready(None) => {
                return Poll::Ready(Err(anyhow::anyhow!("multiplexed connection closed")))
            }
            Poll::Pending => {}
        }
        let request = match waiting.take() {
            Some(request) => request,
            None => match std::task::ready!(requests.poll_recv(cx)) {
                Some(request) => request,
                None => return Poll::Ready(Ok(())),
            },
        };
        if !request.is_closed() {
            match conn.poll_new_outbound(cx) {
                Poll::Ready(stream) => {
                    let _ = request.send(stream?);
                }
                Poll::Pending => {
                    waiting = Some(request);
                    return Poll::Pending;
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

async fn inbound(conn: &mut Carrier) -> Result<yamux::Stream> {
    poll_fn(|cx| conn.poll_next_inbound(cx))
        .await
        .context("native multiplexed connection closed")?
        .context("native stream transport failed")
}

pub(super) async fn server<F>(
    wire: Wire,
    control: impl FnOnce(Wire) -> F,
    dispatch: impl Fn(Wire, Message) -> Result<()>,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    let mut conn = carrier(wire, Mode::Server);
    // No child can claim a ticket or private access before the control
    // stream is established. Poll the carrier while reading the first frame.
    let mut first = timeout(DEADLINE, async {
        let stream = inbound(&mut conn).await?;
        ensure!(stream.id().val() == 1, "invalid control stream id");
        let mut first: Wire = Box::new(stream.compat());
        tokio::select! {
            message = recv(&mut first) => ensure!(matches!(message?, Message::Ping {}), "invalid multiplex handshake"),
            _ = inbound(&mut conn) => bail!("connection ended or child opened before control handshake"),
        }
        Ok::<_,anyhow::Error>(first)
    }).await.context("missing multiplexed control handshake")??;
    let session = async move {
        send(&mut first, &Message::Pong {}).await?;
        control(first).await
    };
    let children = futures::stream::poll_fn(move |cx| {
        conn.poll_next_inbound(cx).map(|next| next.map(|result| {
            result.map(|stream| Box::new(stream.compat()) as Wire).map_err(Into::into)
        }))
    });
    tokio::select! {
        result = session => result,
        result = drive_server(children, dispatch) => result,
    }
}

pub(super) async fn drive_server(
    children: impl futures::Stream<Item = Result<Wire>>,
    dispatch: impl Fn(Wire, Message) -> Result<()>,
) -> Result<()> {
    // Never await the first frame inline. The same driver must keep moving
    // other streams (including control) while a slow opener is incomplete.
    let mut opening = FuturesUnordered::new();
    tokio::pin!(children);
    loop {
        tokio::select! {
            stream = children.next() => {
                let Some(stream) = stream else { return Ok(()) };
                let mut wire = stream?;
                if opening.len() == PENDING {
                    // The transport has a separate hard cap. Discard the
                    // excess child without disturbing established streams.
                    continue;
                }
                opening.push(async move {
                    let first = timeout(DEADLINE, recv(&mut wire)).await;
                    (wire, first)
                });
            }
            Some((wire, first)) = opening.next(), if !opening.is_empty() => {
                // A cancelled, expired or rejected child closes only that stream.
                if let Ok(Ok(message)) = first {
                    let _ = dispatch(wire, message);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn incomplete_control_cannot_authorize_child_streams() {
        let (left, right) = tokio::io::duplex(1024);
        let mut conn = carrier(Box::new(left), Mode::Client);
        let mut control = poll_fn(|cx| conn.poll_new_outbound(cx))
            .await
            .unwrap()
            .compat();
        let (tx, rx) = mpsc::channel(4);
        let mut tasks = JoinSet::new();
        tasks.spawn(drive_client(conn, rx));
        let opener = Opener(tx);
        let send_early = async {
            control.write_all(&[0, 0]).await.unwrap();
            control.flush().await.unwrap();
            let mut child = opener.open().await.unwrap();
            let _ = send(&mut child, &Message::Ping {}).await;
            std::future::pending::<()>().await;
        };
        let check = server(
            Box::new(right),
            |_| async { panic!("accepted partial control") },
            |_, _| panic!("admitted child before control"),
        );
        tokio::select! {
            result = timeout(Duration::from_secs(2), check) => assert!(result.unwrap().is_err()),
            _ = send_early => unreachable!(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_maximum_frames_release_all_opening_slots() {
        let (tx, rx) = mpsc::channel(PENDING + 1);
        let (accepted, mut seen) = mpsc::channel(1);
        let driver = tokio::spawn(drive_server(tokio_stream::wrappers::ReceiverStream::new(rx),
            move |_, msg| {
                assert!(matches!(msg, Message::Ping {}));
                accepted.try_send(()).unwrap();
                Ok(())
            }));
        let mut peers = Vec::new();
        for _ in 0..=PENDING {
            let (mut peer, wire) = tokio::io::duplex(8192);
            peer.write_u32(MAX_MESSAGE as u32).await.unwrap();
            peer.write_all(&[b' '; 4096]).await.unwrap();
            tx.send(Ok(Box::new(wire) as Wire)).await.unwrap();
            peers.push(peer);
        }
        let start = tokio::time::Instant::now();
        // One overflow is discarded immediately. The others expire at their deadlines.
        assert_eq!(peers.pop().unwrap().read(&mut [0]).await.unwrap(), 0);
        assert_eq!(start.elapsed(), Duration::ZERO);
        tokio::time::advance(DEADLINE + Duration::from_millis(1)).await;
        for mut peer in peers {
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        }
        let (mut peer, wire) = tokio::io::duplex(128);
        send(&mut peer, &Message::Ping {}).await.unwrap();
        tx.send(Ok(Box::new(wire) as Wire)).await.unwrap();
        seen.recv().await.unwrap();
        drop(tx);
        driver.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn incomplete_and_invalid_children_do_not_block_control_or_siblings() {
        let (left, right) = tokio::io::duplex(2048);
        let (tx, mut rx) = mpsc::channel(2);
        let gateway = server(
            Box::new(right),
            |mut control| async move {
                while let Message::Ping {} = recv(&mut control).await? {
                    send(&mut control, &Message::Pong {}).await?;
                }
                Ok(())
            },
            |stream, first| {
                ensure!(matches!(first, Message::Ping {}), "unexpected child");
                tx.try_send(stream).map_err(|_| anyhow::anyhow!("full"))
            },
        );
        let test = async {
            let mut tasks = JoinSet::new();
            let (mut control, streams) = client(Box::new(left), &mut tasks).await.unwrap();
            let mut slow = streams.open().await.unwrap();
            slow.write_all(&[0, 0, 0]).await.unwrap();
            let mut malformed = streams.open().await.unwrap();
            malformed.write_u32((MAX_MESSAGE + 1) as u32).await.unwrap();
            assert_eq!(malformed.read(&mut [0]).await.unwrap(), 0);
            let mut rejected = streams.open().await.unwrap();
            send(&mut rejected, &Message::Pong {}).await.unwrap();
            assert_eq!(rejected.read(&mut [0]).await.unwrap(), 0);
            send(&mut control, &Message::Ping {}).await.unwrap();
            assert!(matches!(recv(&mut control).await.unwrap(), Message::Pong {}));
            let mut valid = streams.open().await.unwrap();
            send(&mut valid, &Message::Ping {}).await.unwrap();
            let mut peer = rx.recv().await.unwrap();
            send(&mut peer, &Message::Pong {}).await.unwrap();
            assert!(matches!(recv(&mut valid).await.unwrap(), Message::Pong {}));
        };
        tokio::select! {
            result = timeout(Duration::from_secs(3), test) => result.unwrap(),
            result = gateway => panic!("unexpected gateway exit: {result:?}"),
        }
    }
}

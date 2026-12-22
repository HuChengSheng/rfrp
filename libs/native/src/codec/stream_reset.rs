use super::*;
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn golden_vectors_are_distinct_from_fin_and_empty_datagrams() -> Result<()> {
    let mut buf = vec![0x55; 42];
    let mut body = Vec::new();
    for code in 0..=5 {
        let reason = ResetReason::try_from(code)?;
        let bytes = [3, 0, 0, 0, 1, 0, 0, 0, 1, code];
        assert_eq!(reason.bytes(), bytes);
        let (mut tx, mut rx) = duplex(1);
        let ((), event) = tokio::try_join!(
            reason.send(&mut tx),
            read_frame(&mut rx, &mut buf, true, 1..=BLOCK_LIMIT)
        )?;
        assert!(matches!(event, Frame::Reset(r) if r == reason));
        assert!(
            read_block(&mut bytes.as_slice(), &mut body, true, 0..=65507)
                .await
                .is_err()
        );
        assert!(
            read_block(&mut bytes.as_slice(), &mut body, true, 20..=1400)
                .await
                .is_err()
        );
    }
    let mut empty = header(RAW, 0, 0).to_vec();
    empty.extend(header(FIN, 0, 0));
    let mut reader = empty.as_slice();
    assert_eq!(
        read_block(&mut reader, &mut body, false, 0..=65507).await?,
        Some(9)
    );
    assert_eq!(
        read_block(&mut reader, &mut body, false, 0..=65507).await?,
        None
    );
    Ok(())
}

#[tokio::test]
async fn malformed_and_torn_frames_do_not_reset_the_peer() {
    let mut msg = ResetReason::PeerReset.bytes();
    msg[9] = 255;
    for (data, cause) in [
        (vec![], Failure::Interrupted),
        (msg[..1].to_vec(), Failure::Truncated),
        (msg[..8].to_vec(), Failure::Truncated),
        (msg[..9].to_vec(), Failure::Truncated),
        (msg.to_vec(), Failure::InvalidFrame),
        (header(RESET, 0, 0).to_vec(), Failure::InvalidFrame),
        (header(RESET, 1, 2).to_vec(), Failure::InvalidFrame),
        (header(RESET, 2, 1).to_vec(), Failure::InvalidFrame),
        (
            header(RESET, u32::MAX as usize, 1).to_vec(),
            Failure::InvalidFrame,
        ),
        (header(11, 1, 1).to_vec(), Failure::InvalidFrame),
        (header(RAW, 7, 7).to_vec(), Failure::Truncated),
    ] {
        let mut buf = vec![];
        let err = read_frame(&mut data.as_slice(), &mut buf, true, 1..=BLOCK_LIMIT)
            .await
            .err()
            .unwrap();
        assert_eq!(failure(&err), Some(cause));
        assert!(buf.capacity() < BLOCK_LIMIT);
    }
}

#[tokio::test]
async fn incoming_reset_stops_both_directions_and_is_not_echoed() -> Result<()> {
    for code in 0..=3 {
        let reason = ResetReason::try_from(code)?;
        let (mut app, socket) = duplex(32);
        let (mut peer, wire) = duplex(128);
        let progress = RelayProgress::default();
        peer.write_all(&header(RAW, 2, 2)).await?;
        peer.write_all(b"ok").await?;
        peer.write_all(&reason.bytes()).await?;
        peer.write_all(&reason.bytes()).await?;
        let err = timeout(
            Duration::from_secs(1),
            transfer(socket, wire, Compression::On, Some(&progress), None),
        )
        .await?
        .unwrap_err();
        assert_eq!(failure(&err), Some(Failure::Remote(reason)));
        let mut data = Vec::new();
        app.read_to_end(&mut data).await?;
        assert_eq!(&data, b"ok");
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        let stats = progress.snapshot();
        assert_eq!(
            (
                stats.received_plain,
                stats.received_framed,
                stats.sent_framed
            ),
            (2, 21, 0)
        );
    }
    Ok(())
}

#[tokio::test]
async fn reverse_reset_after_fin_and_private_forward_once() -> Result<()> {
    let (mut visitor, left) = duplex(128);
    let (right, mut provider) = duplex(128);
    let progress = RelayProgress::default();
    let relay = forward_frames(
        left,
        right,
        Compression::On,
        Compression::Off,
        false,
        &progress,
    );
    let traffic = async {
        visitor.write_all(&header(FIN, 0, 0)).await.unwrap();
        let mut fin = [0; 9];
        provider.read_exact(&mut fin).await.unwrap();
        assert_eq!(fin, header(FIN, 0, 0));
        let reset = ResetReason::PeerReset.bytes();
        provider.write_all(&reset).await.unwrap();
        let mut reply = Vec::new();
        visitor.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, reset);
        assert_eq!(provider.read(&mut fin).await.unwrap(), 0);
    };
    let (result, ()) = timeout(Duration::from_secs(1), async {
        tokio::join!(relay, traffic)
    })
    .await?;
    assert_eq!(
        failure(&result.unwrap_err()),
        Some(Failure::Remote(ResetReason::PeerReset))
    );
    assert_eq!(progress.snapshot().received_framed, 10);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn reset_write_deadline_includes_flush_and_shutdown() {
    let (mut tx, _rx) = duplex(4);
    let start = tokio::time::Instant::now();
    let err = ResetReason::PeerReset.send(&mut tx).await.unwrap_err();
    assert_eq!(failure(&err), Some(Failure::ResetSend));
    assert_eq!(start.elapsed(), RESET_TIMEOUT);
}

#[tokio::test]
async fn policy_cancellation_never_appends_to_a_torn_frame() -> Result<()> {
    for capacity in [4, 11, 64] {
        let (mut app, socket) = duplex(64);
        let (mut peer, wire) = duplex(capacity);
        let (stop, mut watch) = tokio::sync::watch::channel(());
        let task = tokio::spawn(async move {
            transfer_stream::<64>(socket, wire, Compression::Off, None, None, Some(&mut watch))
                .await
        });
        let mut data = Vec::new();
        if capacity < 64 {
            app.write_all(&[0x55; 32]).await?;
            let mut first = [0; 1];
            peer.read_exact(&mut first).await?;
            data.extend(first);
        }
        stop.send_replace(());
        let err = timeout(Duration::from_secs(1), task).await??.unwrap_err();
        assert_eq!(
            failure(&err),
            Some(if capacity == 64 {
                Failure::Local(ResetReason::Cancelled)
            } else {
                Failure::PolicyAbort
            })
        );
        peer.read_to_end(&mut data).await?;
        if capacity == 64 {
            assert_eq!(data, ResetReason::Cancelled.bytes());
        } else {
            let mut expected = header(RAW, 32, 32).to_vec();
            expected.extend([0x55; 32]);
            assert!(expected.starts_with(&data) && data.len() < expected.len());
        }
    }
    Ok(())
}

#[test]
fn external_reset_is_not_inferred_from_other_errors() {
    use std::io::ErrorKind::*;
    for (kind, reason) in [
        (ConnectionReset, ResetReason::PeerReset),
        (TimedOut, ResetReason::Timeout),
        (BrokenPipe, ResetReason::IoError),
        (ConnectionAborted, ResetReason::IoError),
    ] {
        assert_eq!(
            failure(&reset::local(kind.into())),
            Some(Failure::Local(reason))
        );
    }
    assert_eq!(
        failure(&anyhow::Error::new(std::io::Error::from(ConnectionReset))),
        None
    );
}

#[tokio::test]
async fn transport_loss_after_native_fin_releases_a_silent_local_peer() -> Result<()> {
    for extra in [false, true] {
        let (mut local, socket) = duplex(64);
        let (mut peer, wire) = duplex(64);
        let task = tokio::spawn(transfer(socket, wire, Compression::Off, None, None));
        peer.write_all(&header(FIN, 0, 0)).await?;
        assert_eq!(local.read(&mut [0]).await?, 0);
        if extra {
            peer.write_all(b"x").await?;
        } else {
            drop(peer);
        }
        let err = timeout(Duration::from_secs(1), task).await??.unwrap_err();
        assert_eq!(failure(&err), Some(if extra { Failure::InvalidFrame } else { Failure::Interrupted }));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn native_half_close_still_accepts_delayed_reverse_data() -> Result<()> {
    let (mut local, socket) = duplex(64);
    let (mut peer, wire) = duplex(64);
    let task = tokio::spawn(transfer(socket, wire, Compression::Off, None, None));
    peer.write_all(&header(FIN, 0, 0)).await?;
    assert_eq!(local.read(&mut [0]).await?, 0);
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(!task.is_finished());
    local.write_all(b"reply").await?;
    local.shutdown().await?;
    let mut reply = vec![];
    peer.read_to_end(&mut reply).await?;
    let mut expected = header(RAW, 5, 5).to_vec();
    expected.extend_from_slice(b"reply");
    expected.extend(header(FIN, 0, 0));
    assert_eq!(reply, expected);
    assert_eq!(task.await??.sent_plain, 5);
    Ok(())
}

#[tokio::test]
async fn reset_after_our_fin_is_consumed_without_writing_a_second_frame() -> Result<()> {
    let (mut app, socket) = duplex(64);
    let (mut peer, wire) = duplex(64);
    let task = tokio::spawn(transfer(socket, wire, Compression::Off, None, None));
    app.shutdown().await?;
    let mut fin = [0; HEADER_LEN];
    peer.read_exact(&mut fin).await?;
    assert_eq!(fin, header(FIN, 0, 0));
    peer.write_all(&ResetReason::PeerReset.bytes()).await?;
    let result = timeout(Duration::from_secs(1), task).await??;
    assert_eq!(
        failure(&result.unwrap_err()),
        Some(Failure::Remote(ResetReason::PeerReset))
    );
    assert_eq!(peer.read(&mut fin).await?, 0);
    Ok(())
}

#[tokio::test]
async fn concurrent_resets_and_late_cancellation_do_not_append_after_fin() -> Result<()> {
    let (mut app, socket) = duplex(32);
    let (mut peer, wire) = duplex(32);
    let (signal, mut stop) = tokio::sync::watch::channel(());
    let task = tokio::spawn(async move {
        transfer_stream::<64>(socket, wire, Compression::Off, None, None, Some(&mut stop)).await
    });
    app.shutdown().await?;
    let mut fin = [0; HEADER_LEN];
    peer.read_exact(&mut fin).await?;
    assert_eq!(fin, header(FIN, 0, 0));
    peer.write_all(&ResetReason::PeerReset.bytes()).await?;
    signal.send_replace(());
    let result = timeout(Duration::from_secs(1), task).await??;
    assert_eq!(failure(&result.unwrap_err()), Some(Failure::PolicyAbort));
    assert_eq!(peer.read(&mut fin).await?, 0);
    Ok(())
}

#[tokio::test]
async fn dropping_a_live_relay_aborts_only_its_dedicated_endpoint() -> Result<()> {
    use tokio::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut peer = TcpStream::connect(listener.local_addr()?).await?;
    let (tcp, _) = listener.accept().await?;
    let (mut far, wire) = duplex(64);
    let task =
        tokio::spawn(TcpEndpoint::new(tcp).transfer(wire, Compression::Off, None, None, None));
    far.write_all(&header(RAW, 2, 2)).await?;
    far.write_all(b"hi").await?;
    let mut bytes = [0; 2];
    timeout(Duration::from_secs(1), peer.read_exact(&mut bytes)).await??;
    assert_eq!(bytes, *b"hi");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let end = timeout(Duration::from_secs(1), peer.read(&mut bytes)).await?;
    assert_eq!(end.unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
    Ok(())
}

//! The visitor and HTTP server each close only their own TLS writer.
use super::*;
use crate::codec::{failure, RelayFailure, ResetReason};
use tokio::io::{duplex, DuplexStream};
use tokio_rustls::{client::TlsStream, rustls, TlsConnector};

async fn response(visitor_first: bool) -> Result<(TlsStream<DuplexStream>, tokio::task::JoinHandle<Result<()>>)> {
    let identity = rcgen::generate_simple_self_signed(vec!["bridge.test".into()])?;
    let cert = identity.cert.der().clone();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_pair.serialize_der());
    let (acceptor, _) = crate::tls::visitor_acceptor(vec![cert.clone()], key.into(), Some(false))?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert)?;
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let (visitor, bridge) = duplex(8192);
    let task = tokio::spawn(async move {
        // A retired route returns a complete 503 and exercises Hyper's normal shutdown.
        serve_bridge(bridge, Some(&acceptor), |_| {}, || None).await
    });
    let mut tls = TlsConnector::from(Arc::new(config))
        .connect("bridge.test".try_into()?, visitor)
        .await?;
    tls.write_all(b"GET / HTTP/1.1\r\nHost: bridge.test\r\nConnection: close\r\n\r\n")
        .await?;
    tls.flush().await?;
    if visitor_first {
        tls.shutdown().await?;
    }
    let mut response = Vec::new();
    tls.read_to_end(&mut response).await?;
    assert!(response.starts_with(b"HTTP/1.1 503 "));
    if !visitor_first {
        assert!(!task.is_finished());
    }
    Ok((tls, task))
}

#[tokio::test(start_paused = true)]
async fn visitor_can_half_close_before_receiving_the_response() -> Result<()> {
    let (_tls, task) = response(true).await?;
    task.await??;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn bridge_receives_late_close_notify_before_releasing_the_work_stream() -> Result<()> {
    let (mut tls, task) = response(false).await?;
    tokio::time::advance(Duration::from_millis(350)).await;
    tls.shutdown().await?;
    task.await??;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_visitor_and_missing_work_fin_share_one_deadline() -> Result<()> {
    for send_alert in [false, true] {
        let (mut tls, task) = response(false).await?;
        let start = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_millis(700)).await;
        if send_alert {
            tls.get_mut().1.send_close_notify();
            tls.flush().await?;
        }
        assert!(!task.is_finished());
        let err = task.await?.unwrap_err();
        assert_eq!(failure(&err), Some(RelayFailure::Local(ResetReason::Timeout)));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }
    Ok(())
}

#[tokio::test]
async fn missing_alert_and_unexpected_application_data_are_not_clean_shutdowns() -> Result<()> {
    for write_data in [false, true] {
        let (mut tls, task) = response(false).await?;
        if write_data {
            tls.write_all(b"extra").await?;
            tls.flush().await?;
        } else {
            tls.get_mut().0.shutdown().await?;
        }
        assert_eq!(failure(&task.await?.unwrap_err()), Some(RelayFailure::TlsClose));
    }
    Ok(())
}

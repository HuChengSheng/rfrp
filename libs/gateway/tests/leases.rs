//! Exercise the exact Tokio bindings used by both gateway modes.
use gateway_core::Bound;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Barrier;
use tokio::time::timeout;
use tokio_stream::StreamExt;

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[tokio::test]
async fn lease_accepts_on_the_original_ephemeral_socket() {
    let mut listener = Bound::tcp(LOCAL, 0).await.unwrap();
    let addr = listener.socket().local_addr().unwrap();
    assert_ne!(listener.port(), 0);
    assert_eq!(listener.port(), addr.port());
    let client = TcpStream::connect(addr).await.unwrap();
    let (accepted, peer) = timeout(Duration::from_secs(2), listener.next())
        .await.unwrap().unwrap().unwrap();
    assert_eq!(peer, client.local_addr().unwrap());
    assert_eq!(accepted.local_addr().unwrap(), addr);
    drop(listener);
    let _next = Bound::tcp(LOCAL, addr.port()).await.unwrap();
}

#[tokio::test]
async fn lease_closes_socket_before_releasing_policy_guard() {
    struct CheckClosed(SocketAddr);
    impl Drop for CheckClosed {
        fn drop(&mut self) {
            // The policy must be able to reclaim this port at release time.
            std::net::TcpListener::bind(self.0).unwrap();
        }
    }
    let socket = Bound::tcp(LOCAL, 0).await.unwrap();
    let addr = socket.socket().local_addr().unwrap();
    let held = socket.with_guard(|port| {
        assert_eq!(port, addr.port());
        CheckClosed(addr)
    });
    assert_eq!(TcpListener::bind(addr).await.unwrap_err().kind(), io::ErrorKind::AddrInUse);
    drop(held);
}

#[tokio::test]
async fn lease_tcp_and_udp_ownership_is_independent() {
    let socket = Bound::udp(LOCAL, 0).await.unwrap();
    let port = socket.port();
    let listener = Bound::tcp(LOCAL, port).await.unwrap();
    drop(listener);
    let _next = Bound::tcp(LOCAL, port).await.unwrap();
    assert_eq!(Bound::udp(LOCAL, port).await.unwrap_err().kind(), io::ErrorKind::AddrInUse);
    drop(socket);
    let _rebound = Bound::udp(LOCAL, port).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_concurrent_exclusive_claims_have_one_winner() {
    let port = Bound::tcp(LOCAL, 0).await.unwrap().port();
    let start = Arc::new(Barrier::new(2));
    let attempt = || {
        let ready = start.clone();
        tokio::spawn(async move {
            ready.wait().await;
            Bound::tcp(LOCAL, port).await
        })
    };
    let (first, second) = tokio::join!(attempt(), attempt());
    let results = [first.unwrap(), second.unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    let failure = results.iter().find_map(|r| r.as_ref().err()).unwrap();
    assert_eq!(failure.kind(), io::ErrorKind::AddrInUse);
    drop(results);
    let _retry = Bound::tcp(LOCAL, port).await.unwrap();
}

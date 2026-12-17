//! frp HTTP CONNECT multiplexing. The request authority selects a registered proxy.
use crate::{config::Config, http_policy::Credentials, vhost};
use anyhow::{ensure, Context, Result};
use http_body_util::BodyExt;
use hyper::{header::HeaderValue, http::uri::Authority};
use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_util::compat::FuturesAsyncReadCompatExt;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 256;

struct Request {
    authority: Authority,
    credentials: Option<Credentials>,
    head: Vec<u8>,
}

async fn read_request(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Request> {
    let mut limited = reader.take(MAX_HEADER_BYTES as u64);
    let mut head = Vec::new();
    loop {
        let start = head.len();
        ensure!(
            limited.read_until(b'\n', &mut head).await? != 0,
            "incomplete or oversized CONNECT request"
        );
        if matches!(&head[start..], b"\r\n" | b"\n") {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 128];
    let mut req = httparse::Request::new(&mut headers);
    ensure!(
        req.parse(&head)?.is_complete(),
        "incomplete CONNECT request"
    );
    ensure!(req.method == Some("CONNECT"), "expected CONNECT");
    let target = req.path.context("missing CONNECT target")?;
    let mut host = None;
    let mut proxy_auth = None;
    for header in req.headers.iter() {
        if header.name.eq_ignore_ascii_case("host") {
            ensure!(host.replace(header.value).is_none(), "duplicate Host");
        } else if header.name.eq_ignore_ascii_case("proxy-authorization") {
            ensure!(proxy_auth.is_none(), "duplicate Proxy-Authorization");
            proxy_auth = Some(HeaderValue::from_bytes(header.value)?);
        }
    }
    // net/http uses the request-line authority, falling back to Host for
    // origin-form CONNECT requests.
    let name = if target.starts_with('/') {
        std::str::from_utf8(host.context("missing CONNECT Host")?)?
    } else {
        target
    };
    let authority: Authority = name.parse().context("invalid CONNECT authority")?;
    ensure!(
        !authority.as_str().contains('@'),
        "invalid CONNECT authority"
    );
    Ok(Request {
        authority,
        credentials: Credentials::parse(proxy_auth.as_ref()),
        head,
    })
}

async fn not_found(socket: &mut (impl AsyncWrite + Unpin), page: &Path, log: &rfrp_config::logging::Log) -> Result<()> {
    let response = vhost::not_found_response(page, log).await;
    let (parts, mut body) = response.into_parts();
    let mut head = Vec::from(&b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n"[..]);
    for (name, value) in &parts.headers {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    socket.write_all(&head).await?;
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame?.into_data() {
            socket.write_all(&data).await?;
        }
    }
    Ok(())
}

async fn handle(
    socket: TcpStream,
    peer: SocketAddr,
    routes: vhost::Routes,
    cfg: Arc<Config>,
) -> Result<()> {
    let local = socket.local_addr()?;
    // Keep this reader throughout the tunnel. Bytes following the last header
    // may already be buffered even when the visitor sent only one packet.
    let mut socket = BufReader::new(socket);
    let handshake = async {
        let req = read_request(&mut socket).await?;
        let Some((policy, dial)) =
            routes.find_connect(req.authority.host(), req.credentials.as_ref())
        else {
            not_found(&mut socket, &cfg.custom_404_page, &cfg.log).await?;
            return Ok::<_, anyhow::Error>(None);
        };
        if !policy.permits(req.credentials.as_ref()) {
            socket.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"Restricted\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            return Ok(None);
        }
        let prefix = if cfg.tcpmux_passthrough {
            Some(req.head)
        } else {
            socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await?;
            None
        };
        Ok(Some((dial, prefix)))
    };
    let Some((dial, prefix)) = timeout(HANDSHAKE_TIMEOUT, handshake).await?? else {
        return Ok(());
    };
    let (work, _scope) = dial.open_tracked(peer, Some(local)).await?;
    let mut work = work.compat();
    if let Some(prefix) = prefix {
        dial.write_payload(async {
            work.write_all(&prefix).await?;
            work.flush().await?;
            Ok(())
        })
        .await?;
    }
    tokio::select! {
        // CloseProxy removes the route. Established CONNECT tunnels belong
        // to the provider session and retain their original registration.
        _ = dial.pool.source.closed() => {}
        result = tokio::io::copy_bidirectional(&mut socket, &mut work) => { result?; }
    }
    Ok(())
}

pub async fn listen(listener: TcpListener, routes: vhost::Routes, cfg: Arc<Config>) -> Result<()> {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            // Reap completed connections before checking the task count.
            biased;
            Some(ended) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(error) = ended {
                    cfg.log.error(format_args!("tcpmux task failed: {error}"));
                }
            }
            accepted = crate::accept_tcp(&listener, &cfg.log) => {
                let (socket, peer) = accepted?;
                if tasks.len() < MAX_CONNECTIONS {
                    let routes = routes.clone();
                    let cfg = cfg.clone();
                    tasks.spawn(async move {
                        if let Err(error) = handle(socket, peer, routes, cfg.clone()).await {
                            cfg.log.warn(format_args!("tcpmux connection ended: {error}"));
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn authority_and_credentials_preserve_tunnel_bytes() {
        let head = b"CONNECT host.test:443 HTTP/1.1\r\nHost: ignored.test\r\npRoXy-AuThOrIzAtIoN: Basic YTpi\r\n\r\n";
        let payload = b"\0\r\n\xffbinary";
        let wire = [head.as_slice(), payload.as_slice()].concat();
        for capacity in [1, wire.len()] {
            let mut reader = BufReader::with_capacity(capacity, wire.as_slice());
            let req = read_request(&mut reader).await.unwrap();
            assert_eq!(req.authority.host(), "host.test");
            assert_eq!(
                req.credentials.as_ref().and_then(Credentials::user),
                Some("a")
            );
            assert_eq!(req.head, head);
            let mut data = Vec::new();
            reader.read_to_end(&mut data).await.unwrap();
            assert_eq!(data, payload);
        }
    }

    #[tokio::test]
    async fn validates_method_headers_and_size_limit() {
        let mut oversized = b"CONNECT demo HTTP/1.1\r\nX: ".to_vec();
        oversized.resize(MAX_HEADER_BYTES, b'a');
        oversized.extend_from_slice(b"\r\n\r\n");
        for input in [
            b"GET / HTTP/1.1\r\nHost: demo\r\n\r\n".as_slice(),
            b"CONNECT demo HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n",
            b"CONNECT demo HTTP/1.1\r\n",
            oversized.as_slice(),
        ] {
            assert!(read_request(&mut BufReader::new(input)).await.is_err());
        }
        let req = read_request(&mut BufReader::new(
            &b"CONNECT / HTTP/1.0\nHost: demo\n\n"[..],
        ))
        .await
        .unwrap();
        assert_eq!(req.authority.host(), "demo");
    }
}

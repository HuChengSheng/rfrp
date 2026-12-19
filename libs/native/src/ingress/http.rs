//! Resolve every request independently, including requests sharing a keep-alive socket.
use super::{domain, Router, Sender, Stream, HEAD};
use base64::{engine::general_purpose::STANDARD, Engine};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full};
use hyper::{
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    header, Request, Response, StatusCode, Version,
};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rfrp_http::headers::{strip_hop, upgrade_protocol};
use std::{
    convert::Infallible,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::timeout,
};

type ResponseBody = UnsyncBoxBody<Bytes, hyper::Error>;
type Upgrade = (
    hyper::upgrade::OnUpgrade,
    hyper::upgrade::OnUpgrade,
    JoinSet<()>,
    tokio_util::sync::DropGuard,
);

fn error(status: StatusCode) -> Response<ResponseBody> {
    let mut res = Response::new(
        Full::new(Bytes::from_static(
            status.canonical_reason().unwrap_or("Error").as_bytes(),
        ))
        .map_err(|never| match never {})
        .boxed_unsync(),
    );
    *res.status_mut() = status;
    res
}

// Cancellation of the response body must release the work driver, including
// when an HTTP/2 visitor resets a single stream.
struct Download {
    incoming: Incoming,
    _driver: JoinSet<()>,
    cancel: Option<tokio_util::sync::DropGuard>,
}

impl Drop for Download {
    fn drop(&mut self) {
        // Allow the tunnel to finish its normal FIN exchange on success.
        // A reset before the end of the body must also stop the relay.
        if self.incoming.is_end_stream() {
            if let Some(guard) = self.cancel.take() {
                guard.disarm();
            }
        }
    }
}
impl Body for Download {
    type Data = Bytes;
    type Error = hyper::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.incoming).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.incoming.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.incoming.size_hint()
    }
}

fn host(req: &Request<Incoming>, tls: Option<&str>) -> Result<String, StatusCode> {
    use hyper::http::uri::Authority;
    let mut iter = req.headers().get_all(header::HOST).iter();
    let header = iter
        .next()
        .map(|value| {
            value
                .to_str()
                .ok()
                .and_then(|s| s.parse::<Authority>().ok())
                .ok_or(StatusCode::BAD_REQUEST)
        })
        .transpose()?;
    if iter.next().is_some() || req.method() == hyper::Method::CONNECT {
        return Err(StatusCode::BAD_REQUEST);
    }
    let authority = req.uri().authority();
    if req.version() != Version::HTTP_2 && authority.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(scheme) = req.uri().scheme_str() {
        if scheme != if tls.is_some() { "https" } else { "http" } {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let origin = authority
        .or(header.as_ref())
        .ok_or(StatusCode::BAD_REQUEST)?;
    if origin.as_str().contains('@') || header.as_ref().is_some_and(|h| h != origin) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let name = domain(origin.host()).map_err(|_| StatusCode::BAD_REQUEST)?;
    if tls.is_some_and(|s| s != name) {
        return Err(StatusCode::MISDIRECTED_REQUEST);
    }
    Ok(name)
}

pub(super) fn authenticated(
    headers: &header::HeaderMap,
    name: header::HeaderName,
    auth: &rfrp_proxy::Credentials,
) -> bool {
    let mut values = headers.get_all(name).iter();
    values
        .next()
        .filter(|_| values.next().is_none())
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        .and_then(|(_, encoded)| STANDARD.decode(encoded).ok())
        .is_some_and(|raw| {
            raw.iter()
                .position(|b| *b == b':')
                .is_some_and(|idx| auth.matches(&raw[..idx], &raw[idx + 1..]))
        })
}

async fn dispatch(
    mut request: Request<Incoming>,
    router: Arc<Router>,
    peer: SocketAddr,
    tls: Option<&str>,
    mut upgrade: Option<mpsc::Sender<Upgrade>>,
) -> Response<ResponseBody> {
    let host = match host(&request, tls) {
        Ok(host) => host,
        Err(status) => return error(status),
    };
    let Some(path) = rfrp_http::routing::route_path(request.uri().path()) else {
        return error(StatusCode::BAD_REQUEST);
    };
    let table = router.table();
    let Some(group) = table.lookup(&host, &path) else {
        return error(StatusCode::NOT_FOUND);
    };
    if let Some(auth) = &group.auth {
        if !authenticated(request.headers(), header::AUTHORIZATION, auth) {
            let mut res = error(StatusCode::UNAUTHORIZED);
            res.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Basic realm=\"rfrp\""),
            );
            return res;
        }
        request.headers_mut().remove(header::AUTHORIZATION);
    }
    let Some(tx) = group.choose(peer.ip()) else {
        return error(StatusCode::SERVICE_UNAVAILABLE);
    };
    drop(table);
    let protocol = upgrade_protocol(request.headers());
    if protocol.is_some() && upgrade.is_none() {
        return error(StatusCode::BAD_REQUEST);
    }
    let down = protocol.as_ref().map(|_| hyper::upgrade::on(&mut request));
    let authority = request.uri().authority().map(|a| a.as_str().to_owned());
    let target = request
        .uri()
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| hyper::http::uri::PathAndQuery::from_static("/"));
    *request.uri_mut() = target.into();
    *request.version_mut() = Version::HTTP_11;
    let headers = request.headers_mut();
    strip_hop(headers);
    if let Some(a) = authority {
        let Ok(host) = a.parse() else {
            return error(StatusCode::BAD_REQUEST);
        };
        headers.insert(header::HOST, host);
    }
    if !headers.contains_key(header::HOST) {
        return error(StatusCode::BAD_REQUEST);
    }
    for name in [
        "forwarded",
        "x-real-ip",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-port",
        "x-forwarded-proto",
        "expect",
    ] {
        headers.remove(name);
    }
    headers.insert("x-forwarded-for", peer.ip().to_string().parse().unwrap());
    headers.insert("x-forwarded-host", headers[header::HOST].clone());
    headers.insert(
        "x-forwarded-proto",
        header::HeaderValue::from_static(if tls.is_some() { "https" } else { "http" }),
    );
    if let Some(value) = &protocol {
        headers.insert(
            header::CONNECTION,
            header::HeaderValue::from_static("upgrade"),
        );
        headers.insert(header::UPGRADE, value.clone());
    } else {
        headers.insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
    }
    let (stream, work) = tokio::io::duplex(32 * 1024);
    let (job, cancel) = Stream::http(work, false);
    if tx.try_send((job, peer)).is_err() {
        return error(StatusCode::SERVICE_UNAVAILABLE);
    }
    let Ok((mut sender, connection)) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
    else {
        return error(StatusCode::BAD_GATEWAY);
    };
    let mut driver = JoinSet::new();
    driver.spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    let mut response = match timeout(Duration::from_secs(60), sender.send_request(request)).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => return error(StatusCode::BAD_GATEWAY),
        Err(_) => return error(StatusCode::GATEWAY_TIMEOUT),
    };
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let (Some(down), Some(up), Some(protocol)) = (down, upgrade.take(), protocol) else {
            return error(StatusCode::BAD_GATEWAY);
        };
        if upgrade_protocol(response.headers()).as_ref() != Some(&protocol) {
            return error(StatusCode::BAD_GATEWAY);
        }
        let origin = hyper::upgrade::on(&mut response);
        // Transfer ownership to the upgrade so a failed handshake also
        // cancels its relay, without ending a live WebSocket at header time.
        if up.try_send((down, origin, driver, cancel)).is_err() {
            return error(StatusCode::BAD_GATEWAY);
        }
        strip_hop(response.headers_mut());
        response.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("upgrade"),
        );
        response.headers_mut().insert(header::UPGRADE, protocol);
        return response.map(|body| body.boxed_unsync());
    }
    strip_hop(response.headers_mut());
    response.map(|incoming| {
        Download {
            incoming,
            _driver: driver,
            cancel: Some(cancel),
        }
        .boxed_unsync()
    })
}

pub(super) async fn serve(
    socket: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    router: Arc<Router>,
    peer: SocketAddr,
    tls: Option<String>,
) -> anyhow::Result<()> {
    let (up, mut upgrades) = mpsc::channel(1);
    let (first, ready) = oneshot::channel();
    let first = std::sync::Mutex::new(Some(first));
    let service = hyper::service::service_fn(move |req: Request<Incoming>| {
        if let Some(signal) = first.lock().unwrap().take() {
            let _ = signal.send(());
        }
        let upgrade = (req.version() == Version::HTTP_11).then(|| up.clone());
        let (router, tls) = (router.clone(), tls.clone());
        async move { Ok::<_, Infallible>(dispatch(req, router, peer, tls.as_deref(), upgrade).await) }
    });
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD)
        .max_buf_size(65536);
    builder
        .http2()
        .max_concurrent_streams(64)
        .max_header_list_size(65536);
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(socket), service);
    tokio::pin!(conn);
    let result = tokio::select! {
        result=&mut conn=>result,
        _=ready=>conn.await,
        _=tokio::time::sleep(HEAD)=>return Ok(()),
    };
    result.map_err(|e| anyhow::anyhow!("HTTP visitor: {e}"))?;
    if let Ok((down, origin, _driver, cancel)) = upgrades.try_recv() {
        let (down, origin) = timeout(HEAD, async { tokio::try_join!(down, origin) }).await??;
        tokio::io::copy_bidirectional(&mut TokioIo::new(down), &mut TokioIo::new(origin)).await?;
        cancel.disarm();
    }
    Ok(())
}

pub(super) async fn probe(tx: &Sender, host: &str, path: &str) -> anyhow::Result<bool> {
    let (socket, work) = tokio::io::duplex(8192);
    // A dropped HTTP client alone only half-closes the duplex stream. Cancel
    // the assigned tunnel as well when the probe times out or its rule retires.
    let (job, _guard) = Stream::http(work, true);
    if tx
        .try_send((job, SocketAddr::from(([127, 0, 0, 1], 0)), None))
        .is_err()
    {
        return Ok(false);
    }
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(socket)).await?;
    let mut driver = JoinSet::new();
    driver.spawn(connection);
    let request = Request::get(path)
        .header(header::HOST, host)
        .header(header::CONNECTION, "close")
        .header(header::USER_AGENT, "rfrp-health")
        .body(http_body_util::Empty::<Bytes>::new())?;
    let res = sender.send_request(request).await?;
    Ok(res.status().is_success())
}

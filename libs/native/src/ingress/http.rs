//! Resolve every request independently, including requests sharing a keep-alive socket.
use super::{domain, Router, Sender, Stream, Table, HEAD};
use base64::{engine::general_purpose::STANDARD, Engine};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full};
use hyper::{
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    header, Request, Response, StatusCode, Version,
};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rfrp_http::headers::{has_token, strip_hop, upgrade_protocol};
use std::{
    convert::Infallible,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot, Notify, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{timeout, Instant},
};
use tokio_util::sync::{CancellationToken, DropGuard};

type ResponseBody = UnsyncBoxBody<Bytes, hyper::Error>;

// Visitor-local fallback for peers without a shareable HTTP registration.
struct KeepAlive {
    idle: Mutex<Option<(Instant, Upstream, OwnedSemaphorePermit)>>,
    available: Notify,
    budget: Arc<Semaphore>,
}

pub(super) struct Upstream {
    current_peer: Option<super::HttpPeer>,
    rule: usize,
    table: Weak<Table>,
    registration: Sender,
    host: header::HeaderValue,
    sender: hyper::client::conn::http1::SendRequest<Incoming>,
    driver: JoinSet<()>,
    cancel: CancellationToken,
}

impl Upstream {
    pub(super) fn matches(&self, table: &Arc<Table>, rule: usize, registration: &Sender, host: &header::HeaderValue) -> bool {
        self.rule == rule && self.table.ptr_eq(&Arc::downgrade(table))
            && self.registration.same_channel(registration)
            && self.host == host && self.sender.is_ready() && !self.cancel.is_cancelled()
    }

    pub(super) fn closed(&self) -> bool {
        self.sender.is_closed() || self.cancel.is_cancelled() || self.table.strong_count() == 0
    }
}

impl KeepAlive {
    const IDLE: Duration = Duration::from_secs(2);

    fn take(
        &self,
        table: &Arc<Table>,
        rule: usize,
        registration: &Sender,
        host: &header::HeaderValue,
    ) -> Option<Upstream> {
        let (since, work, _) = self.idle.lock().unwrap().take()?;
        (since.elapsed() < Self::IDLE && work.matches(table, rule, registration, host)).then_some(work)
    }

    // Only one timer per visitor, independent of the request rate.
    async fn expire(&self) {
        loop {
            self.available.notified().await;
            loop {
                let deadline = {
                    let mut idle = self.idle.lock().unwrap();
                    let Some((since, ..)) = idle.as_ref() else {
                        break;
                    };
                    if since.elapsed() >= Self::IDLE {
                        idle.take();
                        break;
                    }
                    *since + Self::IDLE
                };
                tokio::time::sleep_until(deadline).await;
            }
        }
    }
}

type Upgrade = (
    hyper::upgrade::OnUpgrade,
    hyper::upgrade::OnUpgrade,
    JoinSet<()>,
    DropGuard,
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
    // A chunked Incoming can still report an unknown size after its final poll.
    reached_eof: bool,
    incoming: Incoming,
    work: Option<Upstream>,
    keep: Option<Arc<KeepAlive>>,
    shared: Option<Weak<super::http_pool::Pool>>,
    _load: Option<super::Load>,
    cancel: Option<DropGuard>,
}

impl Drop for Download {
    fn drop(&mut self) {
        if let Some(current) = self.work.as_ref().and_then(|work| work.current_peer.as_ref()) {
            *current.lock().unwrap() = None;
        }
        if !self.reached_eof && !self.incoming.is_end_stream() {
            return;
        }
        // Only an interrupted exchange needs cancellation. Retiring an idle
        // stream closes its duplex endpoint and lets the tunnel exchange FINs.
        if let Some(cancel) = self.cancel.take() {
            cancel.disarm();
        }
        let Some(keep) = &self.keep else { return };
        let Some(work) = self.work.take() else { return };
        let Ok(permit) = keep.budget.clone().try_acquire_owned() else {
            return;
        };
        if let Some(pool) = self.shared.take() {
            if let Some(pool) = pool.upgrade() { pool.put(work, permit); }
            return;
        }
        *keep.idle.lock().unwrap() = Some((Instant::now(), work, permit));
        keep.available.notify_one();
    }
}
impl Body for Download {
    type Data = Bytes;
    type Error = hyper::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = Pin::new(&mut self.incoming).poll_frame(cx);
        match &frame {
            Poll::Ready(None) => self.reached_eof = true,
            Poll::Ready(Some(Ok(frame))) if frame.is_trailers() => self.reached_eof = true,
            Poll::Ready(Some(Err(_))) => {
                self.keep = None;
                self.cancel.take();
            }
            _ => {}
        }
        frame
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
    keep: Arc<KeepAlive>,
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
    let protocol = upgrade_protocol(request.headers());
    // Authenticate and schedule every request before checking for an idle stream.
    let rule = group.rule_id;
    let visitor_close = has_token(request.headers(), header::CONNECTION, "close");
    let eligible = request.version() == Version::HTTP_11
        && matches!(*request.method(), hyper::Method::GET | hyper::Method::HEAD)
        && request.body().is_end_stream()
        && !request.headers().contains_key(header::AUTHORIZATION)
        && !request.headers().contains_key(header::PROXY_AUTHORIZATION)
        && protocol.is_none()
        && group.auth.is_none();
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
    let upstream_host = headers[header::HOST].clone();
    // Linearize checkout against registration replacement and policy publication.
    let (shared, mut cached) = if eligible {
        group.members.iter().find_map(|member| {
            let slot = member.slot.lock().unwrap();
            if !slot.active.as_ref()?.same_channel(tx.owner()) { return None; }
            let pool = slot.http_pool.as_ref()?;
            Some((Some(Arc::downgrade(pool)), pool.take(&table, rule, tx.owner(), &upstream_host)))
        }).unwrap_or_default()
    } else { (None, None) };
    let reuse = eligible && (shared.is_some() || (group.members.len() == 1
        && !visitor_close));
    if reuse && shared.is_none() {
        cached = keep.take(&table, rule, tx.owner(), &upstream_host);
    }
    let generation = Arc::downgrade(&table);
    drop(table);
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
    } else if !reuse {
        headers.insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
    }
    let head = request.method() == hyper::Method::HEAD;
    let deadline = Instant::now() + Duration::from_secs(60);
    let (registration, load) = tx.into_parts();
    let mut load = Some(load);
    let (work, cancel, mut response) = loop {
        let borrowed = cached.is_some();
        let mut work = if let Some(work) = cached.take() {
            if let Some(current) = &work.current_peer { *current.lock().unwrap() = Some(peer); }
            work
        } else {
            let (stream, socket) = tokio::io::duplex(32 * 1024);
            let (mut job, cancel) = Stream::http(socket, false);
            let current_peer = shared.as_ref().map(|_| Arc::new(Mutex::new(Some(peer))));
            if let Stream::Http { current_peer: current, .. } = &mut job {
                *current = current_peer.clone();
            }
            let relay_load = if shared.is_some() { None } else { load.take() };
            if registration.try_send((job, peer, relay_load)).is_err() {
                return error(StatusCode::SERVICE_UNAVAILABLE);
            }
            let Ok((sender, connection)) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
            else {
                return error(StatusCode::BAD_GATEWAY);
            };
            let mut driver = JoinSet::new();
            driver.spawn(async move { let _ = connection.with_upgrades().await; });
            Upstream {
                current_peer,
                rule,
                table: generation.clone(),
                registration: registration.clone(),
                host: upstream_host.clone(),
                sender,
                driver,
                cancel: cancel.disarm(),
            }
        };
        let cancel = work.cancel.clone().drop_guard();
        match tokio::time::timeout_at(deadline, work.sender.try_send_request(request)).await {
            Ok(Ok(res)) => break (work, cancel, res),
            Ok(Err(mut err)) if borrowed && shared.as_ref().is_some_and(|pool| pool.strong_count() != 0)
                && generation.ptr_eq(&Arc::downgrade(&router.table())) => {
                // Only Hyper can prove a request was never submitted. Retry once.
                let Some(unsent) = err.take_message() else { return error(StatusCode::BAD_GATEWAY) };
                request = unsent;
            }
            Ok(Err(_)) => return error(StatusCode::BAD_GATEWAY),
            Err(_) => return error(StatusCode::GATEWAY_TIMEOUT),
        }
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
        if up.try_send((down, origin, work.driver, cancel)).is_err() {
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
    let reusable = reuse
        && !matches!(response.status().as_u16(), 401 | 407)
        && (head || matches!(response.status().as_u16(), 204 | 304)
            || response.headers().contains_key(header::CONTENT_LENGTH)
            || has_token(response.headers(), header::TRANSFER_ENCODING, "chunked"))
        && response.version() == Version::HTTP_11
        && !has_token(response.headers(), header::CONNECTION, "close");
    strip_hop(response.headers_mut());
    response.map(|incoming| {
        Download {
            reached_eof: false,
            incoming,
            work: Some(work),
            keep: reusable.then_some(keep),
            shared,
            _load: load,
            cancel: Some(cancel),
        }
        .boxed_unsync()
    })
}

pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: S,
    router: Arc<Router>,
    peer: SocketAddr,
    tls: Option<String>,
    http1_tls: bool,
) -> anyhow::Result<Option<S>> {
    let (up, mut upgrades) = mpsc::channel(1);
    let keep = Arc::new(KeepAlive {
        idle: Mutex::new(None),
        available: Notify::new(),
        budget: router.hub.idle_http.clone(),
    });
    let idle = keep.clone();
    let (first, ready) = oneshot::channel();
    let first = std::sync::Mutex::new(Some(first));
    let service = hyper::service::service_fn(move |req: Request<Incoming>| {
        if let Some(signal) = first.lock().unwrap().take() {
            let _ = signal.send(());
        }
        let upgrade = (req.version() == Version::HTTP_11).then(|| up.clone());
        let (router, tls) = (router.clone(), tls.clone());
        let keep = keep.clone();
        async move {
            Ok::<_, Infallible>(dispatch(req, router, peer, tls.as_deref(), upgrade, keep).await)
        }
    });
    let conn = async {
        if http1_tls {
            // Keep the read side only for non-upgraded HTTP/1. An upgrade
            // transfers the whole socket to the upgraded connection.
            let mut conn = hyper::server::conn::http1::Builder::new()
                .half_close(true)
                .timer(TokioTimer::new())
                .header_read_timeout(HEAD)
                .max_buf_size(65536)
                .serve_connection(TokioIo::new(socket), service)
                .with_upgrades();
            (&mut conn).await?;
            return Ok::<_, anyhow::Error>(conn.into_parts().map(|parts| parts.io.into_inner()));
        }
        let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
        builder.http1().timer(TokioTimer::new()).header_read_timeout(HEAD).max_buf_size(65536);
        builder.http2().max_concurrent_streams(64).max_header_list_size(65536);
        builder.serve_connection_with_upgrades(TokioIo::new(socket), service)
            .await.map_err(|e| anyhow::anyhow!("HTTP visitor: {e}"))?;
        Ok(None)
    };
    tokio::pin!(conn);
    let result = tokio::select! {
        result=&mut conn=>result,
        _=ready=>tokio::select! {
            result=&mut conn=>result,
            _=idle.expire()=>unreachable!(),
        },
        _=tokio::time::sleep(HEAD)=>return Ok(None),
    };
    let socket = result?;
    if let Ok((down, origin, _driver, cancel)) = upgrades.try_recv() {
        let (down, origin) = timeout(HEAD, async { tokio::try_join!(down, origin) }).await??;
        tokio::io::copy_bidirectional(&mut TokioIo::new(down), &mut TokioIo::new(origin)).await?;
        cancel.disarm();
    }
    Ok(socket)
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

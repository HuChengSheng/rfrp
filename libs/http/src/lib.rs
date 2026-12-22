pub mod headers;
pub mod websocket;
pub mod connect;
pub mod routing;
pub mod interim;
pub mod http2;
mod static_file;
pub use static_file::StaticFiles;
pub use static_file::{DashboardAssets, ManagementBody};
mod forward;
mod h2_backend;
pub use forward::ForwardProxy;
use anyhow::{ensure, Context, Result};
use headers::{has_token, strip_hop, upgrade_protocol};
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Empty};
use hyper::{
    body::{Body as HttpBody, Bytes, Frame, Incoming, SizeHint},
    header::{self, HeaderMap, HeaderName, HeaderValue},
    upgrade::OnUpgrade,
    Request, Response, StatusCode, Uri, Version,
};
use hyper_util::{
    client::legacy::{connect::{dns::{GaiResolver, Name}, HttpConnector}, Client},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use http::uri::{Authority, PathAndQuery, Scheme};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use tokio_rustls::rustls::ClientConfig;
use percent_encoding::{percent_decode_str, percent_encode, NON_ALPHANUMERIC};
use std::{collections::BTreeMap, convert::Infallible, net::IpAddr, pin::Pin, sync::Arc,
          task::{Context as TaskContext, Poll}, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite}, sync::{mpsc, oneshot}, time::timeout};

type Body = UnsyncBoxBody<Bytes, hyper::Error>;
type TlsStream = <HttpsConnector<HttpConnector> as tower::Service<Uri>>::Response;
type TlsDialer = tower::util::BoxCloneSyncService<Uri, TlsStream, tower::BoxError>;

// The HTTP/1 path can drain a small, recoverable body on backend error.
// HTTP/2 owns its flow-control window and resets abandoned streams.
enum Upload {
    Http1 {
        body: Option<Incoming>,
        recover: Option<oneshot::Sender<Incoming>>,
    },
    Http2(http2::Upload),
}

impl HttpBody for Upload {
    type Data = Bytes;
    type Error = anyhow::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Result<Frame<Bytes>>>> {
        match self.get_mut() {
            Self::Http1 { body, .. } => {
                let body = body.as_mut().expect("HTTP/1 body present until drop");
                Pin::new(body).poll_frame(cx).map(|frame| frame.map(|result| result.map_err(Into::into)))
            }
            Self::Http2(stream) => Pin::new(stream).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Http1 { body, .. } => body.as_ref().is_none_or(HttpBody::is_end_stream),
            Self::Http2(stream) => stream.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Http1 { body, .. } => body.as_ref().map_or_else(SizeHint::default, HttpBody::size_hint),
            Self::Http2(stream) => stream.size_hint(),
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if let Upload::Http1 { body, recover } = self {
            if let (Some(recover), Some(body)) = (recover.take(), body.take()) {
                let _ = recover.send(body);
            }
        }
    }
}

impl Upload {
    fn recoverable(request: &Request<Incoming>) -> bool {
        request.version() != Version::HTTP_2 && !request.body().is_end_stream()
            && request.body().size_hint().upper().is_some_and(|n| n <= 256 * 1024)
            && !request.headers().contains_key(header::EXPECT)
    }

    fn wrap(request: Request<Incoming>, recoverable: bool) -> (Request<Upload>, Option<oneshot::Receiver<Incoming>>) {
        let (recover, incoming) = if recoverable {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else { (None, None) };
        (request.map(|body| Upload::Http1 { body: Some(body), recover }), incoming)
    }

    async fn drain(incoming: Option<oneshot::Receiver<Incoming>>) {
        if let Some(incoming) = incoming {
            let _ = timeout(Duration::from_millis(250), async {
                if let Ok(mut body) = incoming.await {
                    while let Some(Ok(_)) = body.frame().await {}
                }
            }).await;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum ForwardedHeaders { Remove, PreserveXForwarded }

struct VisitorTls {
    sni: Option<String>,
    source: Option<IpAddr>,
}

fn original_host<B>(req: &Request<B>) -> Option<HeaderValue> {
    req.uri().authority().and_then(|a| HeaderValue::from_str(a.as_str()).ok())
        .or_else(|| req.headers().get(header::HOST).cloned())
}

fn canonical_host(host: &str) -> Option<String> {
    let authority = authority(host).ok()?;
    Some(authority.host().trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase())
}

fn empty(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(Empty::<Bytes>::new().map_err(|e| match e {}).boxed_unsync());
    *response.status_mut() = status;
    response
}

// Resolve only the configured origin. Keep the authority intact for pooling,
// TLS SNI and certificate verification even when the request Host is rewritten.
#[derive(Clone)]
struct BridgeDns(Option<Arc<dyn rfrp_proxy::Resolver>>);

impl tower::Service<Name> for BridgeDns {
    type Response = std::vec::IntoIter<std::net::SocketAddr>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn std::future::Future<Output = std::io::Result<Self::Response>> + Send>>;

    fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let resolver = self.0.clone();
        Box::pin(async move {
            match resolver {
                Some(dns) => Ok(dns.lookup(name.as_str(), 0).await?.into_iter()),
                None => Ok(GaiResolver::new().call(name).await?.collect::<Vec<_>>().into_iter()),
            }
        })
    }
}

enum Backend {
    Http(Client<HttpConnector<BridgeDns>, Upload>),
    Https(Client<TlsDialer, Upload>),
    H2(h2_backend::Origin),
}

struct OriginPool {
    resolver: Option<Arc<dyn rfrp_proxy::Resolver>>,
    max_idle: usize,
    idle_timeout: Duration,
}

pub struct Bridge {
    backend: Authority,
    host: Option<HeaderValue>,
    headers: HeaderMap,
    client: Backend,
    forwarded_headers: ForwardedHeaders,
}

fn authority(input: &str) -> Result<Authority> {
    let addr: Authority = input.parse().context("invalid HTTP plugin authority")?;
    ensure!(!addr.host().is_empty() && !input.contains('@'), "HTTP plugin requires a host without credentials");
    let suffix = &input[addr.host().len()..];
    ensure!(suffix.is_empty() || (suffix.starts_with(':') && addr.port_u16().is_some()),
            "invalid port in HTTP plugin authority");
    Ok(addr)
}

impl Bridge {
    pub fn new(local_addr: &str, rewrite: &str, configured: BTreeMap<String, String>,
               tls: Option<ClientConfig>, forwarded_headers: ForwardedHeaders) -> Result<Self> {
        Self::with_backend_http2(local_addr, rewrite, configured, tls, forwarded_headers, false)
    }

    pub fn with_backend_http2(local_addr: &str, rewrite: &str, configured: BTreeMap<String, String>,
               tls: Option<ClientConfig>, forwarded_headers: ForwardedHeaders, http2: bool) -> Result<Self> {
        // Concurrent visitors often finish in bursts. Keep enough HTTP/1
        // connections for the next burst, then release idle sockets promptly.
        Self::build(local_addr, rewrite, configured, tls, forwarded_headers, http2, OriginPool {
            resolver: None, max_idle: 32, idle_timeout: Duration::from_secs(10),
        })
    }

    pub fn with_resolver(local_addr: &str, rewrite: &str, configured: BTreeMap<String, String>,
               tls: Option<ClientConfig>, forwarded_headers: ForwardedHeaders, http2: bool,
               resolver: Option<Arc<dyn rfrp_proxy::Resolver>>) -> Result<Self> {
        Self::build(local_addr, rewrite, configured, tls, forwarded_headers, http2, OriginPool {
            resolver, max_idle: 2, idle_timeout: Duration::from_secs(90),
        })
    }

    fn build(local_addr: &str, rewrite: &str, configured: BTreeMap<String, String>,
             tls: Option<ClientConfig>, forwarded_headers: ForwardedHeaders, http2: bool,
             pool: OriginPool) -> Result<Self> {
        let OriginPool { resolver, max_idle, idle_timeout } = pool;
        let backend = authority(local_addr).context("invalid HTTP backend address")?;
        let host = if rewrite.is_empty() { None } else {
            Some(HeaderValue::from_str(authority(rewrite)?.as_str()).context("invalid hostHeaderRewrite")?)
        };
        let mut headers = HeaderMap::new();
        for (name, value) in configured {
            let key = HeaderName::from_bytes(name.as_bytes()).context("invalid plugin request header name")?;
            let value = HeaderValue::from_str(&value).context("invalid plugin request header value")?;
            // Host is a distinct field on Go http.Request. The HTTP transport owns framing.
            if key == header::HOST { continue; }
            ensure!(!matches!(key.as_str(), "content-length" | "transfer-encoding" | "connection" | "upgrade"
                | "keep-alive" | "proxy-connection" | "trailer" | "te"),
                "HTTP framing and connection headers cannot be set in plugin requestHeaders");
            ensure!(headers.insert(key, value).is_none(), "duplicate plugin request header");
        }
        let mut connector = HttpConnector::new_with_resolver(BridgeDns(resolver.clone()));
        connector.set_connect_timeout(Some(Duration::from_secs(10)));
        let mut builder = Client::builder(TokioExecutor::new());
        builder.pool_timer(TokioTimer::new()).pool_idle_timeout(idle_timeout).pool_max_idle_per_host(max_idle);
        let client = match tls {
            tls if http2 => Backend::H2(h2_backend::Origin::new(&backend, tls, resolver)?),
            Some(tls) => {
                connector.enforce_http(false);
                let connector = HttpsConnectorBuilder::new().with_tls_config(tls).https_only()
                    .enable_http1().wrap_connector(connector);
                let dialer = tower::timeout::Timeout::new(connector, Duration::from_secs(10));
                Backend::Https(builder.build(TlsDialer::new(dialer)))
            }
            None => Backend::Http(builder.build(connector)),
        };
        Ok(Self { backend, host, headers, client, forwarded_headers })
    }

    pub fn backend_http2(&self) -> bool {
        matches!(self.client, Backend::H2(_))
    }

    pub async fn serve(&self, work: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
                       report: impl Fn(&anyhow::Error) + Sync) -> Result<()> {
        Self::serve_http1(work, None, report, || Some(self)).await.map(drop)
    }

    pub async fn serve_tls(self: Arc<Self>, work: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
                           acceptor: &tokio_rustls::TlsAcceptor, source: Option<IpAddr>,
                           report: impl Fn(&anyhow::Error) + Send + Sync + 'static) -> Result<()> {
        Self::serve_routed(work, Some(acceptor), source, report, move || Some(self.clone())).await.map(drop)
    }

    /// Select an immutable origin when each request is accepted. Never retry
    /// an already dispatched request against a later origin. A retired policy
    /// must return None instead of selecting another service with the same name.
    /// After an ordinary HTTP/1 TLS shutdown, return the read side to the
    /// tunnel owner. HTTP upgrades and HTTP/2 own their own shutdown.
    pub async fn serve_routed<W: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        work: W,
        acceptor: Option<&tokio_rustls::TlsAcceptor>, source: Option<IpAddr>,
        report: impl Fn(&anyhow::Error) + Send + Sync + 'static,
        select: impl Fn() -> Option<Arc<Self>> + Send + Sync + 'static,
    ) -> Result<Option<tokio_rustls::server::TlsStream<W>>> {
        let Some(acceptor) = acceptor else {
            Self::serve_http1(work, None, report, select).await?;
            return Ok(None);
        };
        let socket = timeout(Duration::from_secs(60), acceptor.accept(work)).await.context("visitor TLS handshake timed out")??;
        let session = socket.get_ref().1;
        let visitor = VisitorTls { sni: session.server_name().map(str::to_owned), source };
        if session.alpn_protocol() != Some(b"h2") {
            return Self::serve_http1(socket, Some(&visitor), report, select).await;
        }
        let context = Arc::new((visitor, report));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        http2::serve(socket, deadline, false, |request, mut respond| {
            let selected = select();
            let context = context.clone();
            async move {
                let head = request.method() == hyper::Method::HEAD;
                let response = http2::response(&mut respond, |hints| async move {
                    let Some(bridge) = selected else { return empty(StatusCode::SERVICE_UNAVAILABLE) };
                    if request.method() == hyper::Method::CONNECT {
                        return empty(StatusCode::METHOD_NOT_ALLOWED);
                    }
                    let Ok(mut request) = http2::upload(request, &hints) else {
                        return empty(StatusCode::BAD_REQUEST);
                    };
                    let _guard = (!bridge.backend_http2())
                        .then(|| interim::observe(&mut request, interim::Target::Http2(hints)));
                    let (visitor, report) = &*context;
                    bridge.handle(request.map(Upload::Http2), Some(visitor), None, None, report).await
                }).await?;
                if let Some(response) = response {
                    if let Some((send, body)) = http2::start(&mut respond, response, head, false)? {
                        http2::finish(send, body).await?;
                    }
                }
                Ok(())
            }
        }, |err| (context.1)(&err)).await?;
        Ok(None)
    }

    async fn serve_http1<B: std::ops::Deref<Target = Self> + Send, W: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        work: W,
        visitor: Option<&VisitorTls>, report: impl Fn(&anyhow::Error) + Sync,
        select: impl Fn() -> Option<B> + Sync,
    ) -> Result<Option<W>> {
        let (handoff, mut upgraded) = mpsc::channel(1);
        let (hints, work) = interim::channel(work, true);
        let service = hyper::service::service_fn(|mut request: Request<Incoming>| {
            let selected = select();
            let (handoff, report) = (&handoff, &report);
            let hints = hints.clone().filter(|_| request.version() == Version::HTTP_11);
            async move {
                let Some(bridge) = selected else { return Ok(empty(StatusCode::SERVICE_UNAVAILABLE)) };
                // Each callback belongs to this exact request. Retire it
                // before Hyper starts writing the final response or a 101.
                let _guard = hints.filter(|_| !bridge.backend_http2())
                    .map(|tx| interim::observe(&mut request, interim::Target::Http1(tx)));
                let recoverable = Upload::recoverable(&request);
                let (request, incoming) = Upload::wrap(request, recoverable);
                Ok::<_, Infallible>(bridge.handle(request, visitor, Some(handoff), incoming, report).await)
            }
        });
        let mut connection = hyper::server::conn::http1::Builder::new()
            // A TLS visitor can finish its request direction while the
            // origin is still producing the response.
            .half_close(visitor.is_some())
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(60))
            .max_buf_size(64 * 1024)
            .serve_connection(TokioIo::new(work), service)
            .with_upgrades();
        (&mut connection).await?;
        // Keep the upgraded transfer under the session's work-task limit and cancellation.
        if let Ok((down, up)) = upgraded.try_recv() {
            let (down, up) = timeout(Duration::from_secs(10), async { tokio::try_join!(down, up) }).await??;
            relay_upgrade(TokioIo::new(down), TokioIo::new(up)).await?;
        }
        Ok(connection.into_parts().map(|parts| parts.io.into_inner().into_inner()))
    }

    async fn handle(&self, request: Request<Upload>, visitor: Option<&VisitorTls>,
                    handoff: Option<&mpsc::Sender<(OnUpgrade, OnUpgrade)>>,
                    incoming: Option<oneshot::Receiver<Incoming>>, report: &impl Fn(&anyhow::Error)) -> Response<Body> {
        let incoming_host = original_host(&request);
        if let Some(sni) = visitor.and_then(|v| v.sni.as_deref()) {
            let host = incoming_host.as_ref().and_then(|h| h.to_str().ok()).and_then(canonical_host);
            if host.is_none() || host != canonical_host(sni) {
                return empty(StatusCode::MISDIRECTED_REQUEST);
            }
        }
        self.forward(request, incoming_host, visitor, handoff, incoming).await.unwrap_or_else(|error| {
            report(&error);
            empty(StatusCode::BAD_GATEWAY)
        })
    }

    async fn forward(&self, mut request: Request<Upload>, incoming_host: Option<HeaderValue>,
                     visitor: Option<&VisitorTls>, handoff: Option<&mpsc::Sender<(OnUpgrade, OnUpgrade)>>,
                     incoming: Option<oneshot::Receiver<Incoming>>)
        -> Result<Response<Body>>
    {
        let upgrade = upgrade_protocol(request.headers());
        let down = upgrade.as_ref().map(|_| hyper::upgrade::on(&mut request));
        let trailers = has_token(request.headers(), header::TE, "trailers");
        let host = self.host.clone().or_else(|| incoming_host.clone());
        let path = backend_path(request.uri())?;
        let scheme = match &self.client {
            Backend::Http(_) => Scheme::HTTP,
            Backend::Https(_) => Scheme::HTTPS,
            Backend::H2(origin) => origin.scheme(),
        };
        let h2 = self.backend_http2();
        let destination = if h2 {
            ensure!(upgrade.is_none() && request.method() != hyper::Method::CONNECT,
                    "HTTP/2 backend does not support connection upgrades or CONNECT");
            match &host {
                Some(host) => authority(host.to_str()?)?,
                None => self.backend.clone(),
            }
        } else { self.backend.clone() };
        *request.uri_mut() = Uri::builder().scheme(scheme).authority(destination).path_and_query(path).build()?;
        *request.version_mut() = if h2 { Version::HTTP_2 } else { Version::HTTP_11 };
        let headers = request.headers_mut();
        let visitor_chain = if let Some(ip) = visitor.and_then(|v| v.source) {
            let mut chain = Vec::new();
            for value in headers.get_all("x-forwarded-for") {
                if !chain.is_empty() { chain.extend_from_slice(b", "); }
                chain.extend_from_slice(value.as_bytes());
            }
            if !chain.is_empty() { chain.extend_from_slice(b", "); }
            chain.extend_from_slice(ip.to_string().as_bytes());
            Some(HeaderValue::from_bytes(&chain)?)
        } else { None };
        let forwarded = ["x-forwarded-for", "x-forwarded-host", "x-forwarded-proto"];
        let retained = (self.forwarded_headers == ForwardedHeaders::PreserveXForwarded).then(|| {
            forwarded.map(|key| headers.get_all(key).iter().cloned().collect::<Vec<_>>())
        });
        strip_bridge_hop(headers);
        headers.remove("forwarded");
        for key in forwarded { headers.remove(key); }
        if let Some(values) = retained {
            for (key, list) in forwarded.into_iter().zip(values) {
                for value in list { headers.append(key, value); }
            }
        }
        if visitor.is_some() {
            if let Some(chain) = visitor_chain { headers.insert("x-forwarded-for", chain); }
            if let Some(host) = incoming_host { headers.insert("x-forwarded-host", host); }
            headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        }
        if h2 {
            headers.remove(header::HOST);
        } else if let Some(host) = host { headers.insert(header::HOST, host); }
        if trailers { headers.insert(header::TE, HeaderValue::from_static("trailers")); }
        if let Some(ref protocol) = upgrade {
            headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
            headers.insert(header::UPGRADE, protocol.clone());
        }
        for (key, value) in &self.headers { headers.insert(key, value.clone()); }

        let result: Result<_> = match &self.client {
            Backend::Http(client) => client.request(request).await.map_err(Into::into),
            Backend::Https(client) => client.request(request).await.map_err(Into::into),
            Backend::H2(client) => client.request(request).await,
        };
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                Upload::drain(incoming).await;
                return Err(error);
            }
        };
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            let selected = upgrade_protocol(response.headers()).context("invalid backend upgrade")?;
            ensure!(upgrade.is_some_and(|offered| offered.as_bytes().eq_ignore_ascii_case(selected.as_bytes())),
                    "unexpected backend upgrade");
            let up = hyper::upgrade::on(&mut response);
            handoff.context("unexpected backend upgrade")?.try_send((down.context("missing visitor upgrade")?, up)).context("upgrade already taken")?;
            strip_bridge_hop(response.headers_mut());
            response.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
            response.headers_mut().insert(header::UPGRADE, selected);
        } else {
            strip_bridge_hop(response.headers_mut());
        }
        Ok(response.map(BodyExt::boxed_unsync))
    }
}

async fn relay_upgrade(
    mut visitor: impl AsyncRead + AsyncWrite + Unpin,
    mut origin: impl AsyncRead + AsyncWrite + Unpin,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    // Finish the HTTP response before either side can terminate the tunnel.
    visitor.flush().await?;
    if let Err(error) = tokio::io::copy_bidirectional(&mut visitor, &mut origin).await {
        // An abrupt TLS EOF can follow an authenticated data record in the
        // same poll. The copy loop returns the read error without flushing
        // bytes already accepted by the opposite TLS or compression writer.
        // Finish the outgoing half so a mux stream drop cannot reset
        // queued data before the gateway reads it. Preserve the error
        // and bound cleanup even if the visitor is no longer reading.
        let _ = timeout(Duration::from_secs(1), visitor.shutdown()).await;
        return Err(error);
    }
    Ok(())
}

// Go ReverseProxy preserves a valid RawQuery verbatim. When it needs to
// re-encode it, ParseQuery retains valid entries and Encode sorts their keys.
pub fn backend_path(uri: &Uri) -> Result<PathAndQuery> {
    let path = uri.path_and_query().cloned().unwrap_or_else(|| PathAndQuery::from_static("/"));
    let Some(query) = path.query() else { return Ok(path) };
    if query.split('&').take(10_001).count() > 10_000 {
        return Ok(path.path().parse()?);
    }
    fn valid(part: &str) -> bool {
        !part.contains(';') && part.as_bytes().iter().enumerate().all(|(i, &ch)| ch != b'%' ||
            part.as_bytes().get(i+1..i+3).is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit)))
    }
    if valid(query) { return Ok(path); }
    let decode = |s: &str| percent_decode_str(&s.replace('+', " ")).collect::<Vec<u8>>();
    const ESCAPE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    let escape = |s: &[u8]| percent_encode(s, ESCAPE)
        .to_string().replace("%20", "+");
    let mut params: BTreeMap<Vec<u8>, Vec<Vec<u8>>> = BTreeMap::new();
    for entry in query.split('&').filter(|s| !s.is_empty() && valid(s)) {
        let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
        params.entry(decode(key)).or_default().push(decode(value));
    }
    let mut out = path.path().to_owned();
    let mut delimiter = '?';
    for (key, values) in params {
        let key = escape(&key);
        for value in values {
            out.push(delimiter);
            out.push_str(&key);
            out.push('=');
            out.push_str(&escape(&value));
            delimiter = '&';
        }
    }
    Ok(out.parse()?)
}

// The outgoing transport rebuilds chunk framing. Keep the names of end-to-end
// trailers so hyper can encode the corresponding trailer frames from Incoming.
fn strip_bridge_hop(headers: &mut HeaderMap) {
    let names: Vec<_> = headers.get_all(header::TRAILER).iter()
        .filter_map(|v| v.to_str().ok()).flat_map(|s| s.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .filter(|name| !matches!(name.as_str(), "host" | "connection" | "keep-alive" | "proxy-connection"
            | "proxy-authenticate" | "proxy-authorization" | "content-length" | "transfer-encoding"
            | "te" | "trailer" | "upgrade" | "forwarded" | "x-forwarded-for" | "x-forwarded-host" | "x-forwarded-proto")
            && !has_token(headers, header::CONNECTION, name.as_str()))
        .collect();
    strip_hop(headers);
    for name in names {
        headers.append(header::TRAILER, name.into());
    }
}

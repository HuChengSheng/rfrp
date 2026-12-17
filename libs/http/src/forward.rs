use crate::{authority, empty, headers::strip_hop, Body, TlsDialer, Upload};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use http::{header, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::{body::Incoming, upgrade::OnUpgrade};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{client::legacy::Client, rt::{TokioExecutor, TokioIo, TokioTimer}};
use rfrp_proxy::{Credentials, Destinations, DIAL_TIMEOUT};
use std::{convert::Infallible, io, net::SocketAddr, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite}, net::TcpStream, sync::{mpsc, Semaphore}, time::timeout};
use tokio_rustls::rustls::ClientConfig;

const HEADER_TIMEOUT: Duration = Duration::from_secs(60);

async fn connect(destinations: &Destinations, uri: &Uri, default_port: Option<u16>) -> io::Result<TcpStream> {
    let dest = uri.authority().and_then(|a| authority(a.as_str()).ok()).ok_or(io::ErrorKind::InvalidInput)?;
    let port = dest.port_u16().or(default_port).filter(|p| *p != 0).ok_or(io::ErrorKind::InvalidInput)?;
    let host = dest.host().trim_start_matches('[').trim_end_matches(']');
    destinations.connect_host(host, port).await
}

pub struct ForwardProxy {
    destinations: Destinations,
    slots: Option<Semaphore>,
    credentials: Option<Credentials>,
    client: Client<TlsDialer, Upload>,
}

impl ForwardProxy {
    pub fn frp(user: &str, password: &str, tls: ClientConfig) -> Self {
        Self::new(user, password, Destinations::frp(), None, tls)
    }

    pub fn frp_with_resolver(user: &str, password: &str, tls: ClientConfig,
                             resolver: std::sync::Arc<dyn rfrp_proxy::Resolver>) -> Self {
        Self::new(user, password, Destinations::frp_with_resolver(resolver), None, tls)
    }

    pub fn native(user: &str, password: &str, allowed: &[SocketAddr], limit: usize, tls: ClientConfig) -> Result<Self> {
        ensure!(!user.is_empty() && !user.contains(':') && !password.is_empty(), "http_proxy requires a username without ':' and a password");
        ensure!((1..=65535).contains(&limit), "http_proxy max_connections must be 1 through 65535");
        let destinations = Destinations::native(allowed)?;
        Ok(Self::new(user, password, destinations, Some(limit), tls))
    }

    fn new(user: &str, password: &str, destinations: Destinations, limit: Option<usize>, tls: ClientConfig) -> Self {
        let policy = destinations.clone();
        let dialer = tower::service_fn(move |uri: Uri| {
            let policy = policy.clone();
            async move {
                let port = if uri.scheme_str() == Some("https") { 443 } else { 80 };
                connect(&policy, &uri, Some(port)).await.map(TokioIo::new)
            }
        });
        let connector = HttpsConnectorBuilder::new().with_tls_config(tls)
            .https_or_http().enable_http1().wrap_connector(dialer);
        let client = Client::builder(TokioExecutor::new()).pool_max_idle_per_host(0)
            .build(TlsDialer::new(tower::timeout::Timeout::new(connector, DIAL_TIMEOUT)));
        let credentials = Credentials::configured(user, password);
        Self { destinations, slots: limit.map(Semaphore::new), credentials, client }
    }

    async fn authenticated(&self, request: &Request<Incoming>) -> bool {
        let Some(credentials) = &self.credentials else { return true };
        let Some((scheme, token)) = request.headers().get(header::PROXY_AUTHORIZATION)
            .and_then(|v| v.to_str().ok()).and_then(|v| v.split_once(' ')) else { return false };
        if !scheme.eq_ignore_ascii_case("Basic") { return false; }
        let Ok(decoded) = STANDARD.decode(token) else { return false };
        let Some(split) = decoded.iter().position(|b| *b == b':') else { return false };
        if credentials.matches(&decoded[..split], &decoded[split + 1..]) { return true; }
        tokio::time::sleep(Duration::from_millis(200)).await;
        false
    }

    pub async fn serve(&self, work: impl AsyncRead + AsyncWrite + Unpin + Send + 'static) -> Result<()> {
        let permit = self.slots.as_ref().map(Semaphore::try_acquire).transpose();
        let (send, mut upgraded) = mpsc::channel(1);
        let service = hyper::service::service_fn(|request| async {
            let response = if permit.is_ok() { self.handle(request, &send).await } else {
                let mut response = empty(StatusCode::SERVICE_UNAVAILABLE);
                response.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
                response
            };
            Ok::<_, Infallible>(response)
        });
        hyper::server::conn::http1::Builder::new().timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT).max_buf_size(64 * 1024)
            .serve_connection(TokioIo::new(work), service).with_upgrades().await?;
        if let Ok((down, mut backend)) = upgraded.try_recv() {
            let down = timeout(DIAL_TIMEOUT, down).await??;
            tokio::io::copy_bidirectional(&mut TokioIo::new(down), &mut backend).await?;
        }
        Ok(())
    }

    async fn handle(&self, mut request: Request<Incoming>, handoff: &mpsc::Sender<(OnUpgrade, TcpStream)>) -> Response<Body> {
        let tunnel = request.method() == Method::CONNECT;
        if !self.authenticated(&request).await {
            let mut response = empty(StatusCode::PROXY_AUTHENTICATION_REQUIRED);
            response.headers_mut().insert(header::PROXY_AUTHENTICATE, HeaderValue::from_static("Basic"));
            if tunnel { response.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close")); }
            return response;
        }
        if tunnel {
            if request.uri().scheme().is_some() || request.uri().path_and_query().is_some() {
                return empty(StatusCode::BAD_REQUEST);
            }
            return match connect(&self.destinations, request.uri(), None).await {
                Ok(stream) => match handoff.try_send((hyper::upgrade::on(&mut request), stream)) {
                    Ok(()) => empty(StatusCode::OK),
                    Err(_) => empty(StatusCode::SERVICE_UNAVAILABLE),
                },
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => empty(StatusCode::FORBIDDEN),
                Err(_) => empty(StatusCode::BAD_REQUEST),
            };
        }
        let Some(dest) = request.uri().authority().and_then(|a| authority(a.as_str()).ok()) else {
            return empty(StatusCode::INTERNAL_SERVER_ERROR);
        };
        if !matches!(request.uri().scheme_str(), Some("http" | "https")) {
            return empty(StatusCode::INTERNAL_SERVER_ERROR);
        }
        strip_hop(request.headers_mut());
        // The absolute request target determines the origin Host, including its port.
        let Ok(host) = HeaderValue::from_str(dest.as_str()) else { return empty(StatusCode::BAD_REQUEST) };
        request.headers_mut().insert(header::HOST, host);
        let recoverable = Upload::recoverable(&request);
        let (request, incoming) = Upload::wrap(request, recoverable);
        match timeout(HEADER_TIMEOUT, self.client.request(request)).await {
            Ok(Ok(mut response)) => {
                strip_hop(response.headers_mut());
                response.map(BodyExt::boxed_unsync)
            }
            Ok(Err(error)) => {
                Upload::drain(incoming).await;
                let denied = anyhow::Error::new(error).chain().any(|e|
                    e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied));
                empty(if denied { StatusCode::FORBIDDEN } else { StatusCode::INTERNAL_SERVER_ERROR })
            }
            Err(_) => {
                Upload::drain(incoming).await;
                empty(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    }
}

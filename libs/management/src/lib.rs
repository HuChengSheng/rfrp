//! Internal HTTP client for rfrp command-line management.
//! Dropping a request future cancels the local exchange. A server may already
//! have applied a mutation. This client never automatically retries one.
mod agent;
pub mod compat;
mod gateway;
mod live;
pub use live::{LiveConnection, LiveMapping, LiveMode, LivePage, LiveQuery, LiveSession, LiveTraffic, LiveUdp, UdpDrops};
mod store;
pub use store::{RouteSource, StoreExplanation, StoreKind, StoreSnapshot};
#[cfg(test)]
mod tests;

pub use agent::{ClientHeartbeat, ConfigSnapshot, ControlSession, DrainOutcome, HealthCheck, Heartbeat, ProxyStatus, Status, Tls2RawStats};
pub use agent::{ConfigReload, ConfigSave, ConfigStatus, WorkCredentials};
pub use gateway::{
    CompressionPolicy, PrivatePath,
    Connection, ConnectionTraffic, Event, EventKind, EventPage, EventResource, Mapping, Page, PoolPolicy, Session,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, header::{self, HeaderValue}, Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use std::{net::{IpAddr, SocketAddr}, path::Path, sync::Arc, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite}, net::TcpStream, task::JoinSet};
use tokio_rustls::{rustls::{self, pki_types::{pem::PemObject, CertificateDer, ServerName}}, TlsConnector};

pub const PROXY_TYPES: [&str; 8] = ["tcp", "udp", "http", "https", "tcpmux", "stcp", "sudp", "xtcp"];

const LIMIT: usize = 8 * 1024 * 1024;

pub type Result<T> = std::result::Result<T, Error>;

/// Errors never include credentials, configuration, or an HTTP response body.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("invalid management endpoint or argument")]
    InvalidArgument,
    #[error("loading management HTTPS trust roots")]
    Trust,
    #[error("verifying client management TLS server")]
    Tls,
    #[error("connecting to client management listener")]
    Unavailable,
    #[error("client management request timed out")]
    Timeout,
    #[error("management authorization failed (HTTP {0})")]
    Unauthorized(u16),
    #[error("management resource not found")]
    NotFound,
    #[error("configuration conflict (HTTP {0})")]
    Conflict(u16),
    #[error("management endpoint rejected request (HTTP {0})")]
    Rejected(u16),
    #[error("invalid or incomplete management response")]
    InvalidResponse,
    #[error("management body exceeds 8 MiB")]
    TooLarge,
    #[error("configuration version unavailable")]
    Unversioned,
}

/// Each request uses a new direct connection with no proxy or redirect handling.
#[derive(Clone)]
pub struct Client {
    host: String,
    port: u16,
    authority: HeaderValue,
    tls: Option<(TlsConnector, ServerName<'static>)>,
    auth: Option<HeaderValue>,
    timeout: Duration,
    endpoint: Arc<()>,
}

struct Reply {
    data: Bytes,
    etag: Option<HeaderValue>,
}

impl Client {
    /// Plain HTTP is restricted to loopback. Use an unbracketed IP literal.
    pub fn http(host: &str, port: u16) -> Result<Self> {
        if !host.eq_ignore_ascii_case("localhost") && !host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
            return Err(Error::InvalidArgument);
        }
        Self::new(host, port)
    }

    /// Use a private PEM trust bundle or, if omitted, the system root store.
    /// Construct once and reuse: loading trust roots involves blocking file I/O.
    pub fn https(host: &str, port: u16, server_name: &str, ca: Option<&Path>) -> Result<Self> {
        let mut client = Self::new(host, port)?;
        let name = ServerName::try_from(server_name.to_owned()).map_err(|_| Error::InvalidArgument)?;
        let mut roots = rustls::RootCertStore::empty();
        if let Some(path) = ca {
            for cert in CertificateDer::pem_file_iter(path).map_err(|_| Error::Trust)? {
                roots.add(cert.map_err(|_| Error::Trust)?).map_err(|_| Error::Trust)?;
            }
        } else {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
        if roots.is_empty() { return Err(Error::Trust); }
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots).with_no_client_auth();
        client.tls = Some((TlsConnector::from(Arc::new(config)), name));
        Ok(client)
    }

    fn new(host: &str, port: u16) -> Result<Self> {
        if port == 0 || ServerName::try_from(host).is_err() { return Err(Error::InvalidArgument); }
        let authority = match host.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, port).to_string(),
            Err(_) => format!("{host}:{port}"),
        };
        // A CLI using the listener config may see a wildcard bind address.
        let host = match host {
            "0.0.0.0" => "127.0.0.1",
            "::" => "::1",
            s if s.eq_ignore_ascii_case("localhost") => "127.0.0.1",
            s => s,
        };
        Ok(Self {
            host: host.into(), port, authority: authority.parse().map_err(|_| Error::InvalidArgument)?,
            tls: None, auth: None, timeout: Duration::from_secs(30), endpoint: Arc::new(()),
        })
    }

    pub fn with_auth(mut self, username: &str, password: &str) -> Result<Self> {
        if username.contains(':') { return Err(Error::InvalidArgument); }
        self.auth = if username.is_empty() && password.is_empty() {
            None
        } else {
            let encoded = STANDARD.encode(format!("{username}:{password}"));
            let mut value = HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|_| Error::InvalidArgument)?;
            value.set_sensitive(true);
            Some(value)
        };
        Ok(self)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn get(&self, uri: &str) -> Result<Reply> {
        self.request(Method::GET, uri, "", None).await
    }

    async fn request(&self, method: Method, uri: &str, body: &str, version: Option<&HeaderValue>) -> Result<Reply> {
        if body.len() > LIMIT { return Err(Error::TooLarge); }
        let json = uri.starts_with("/api/store/") && matches!(method, Method::POST | Method::PUT);
        let mut builder = Request::builder().method(method).uri(uri).header(header::HOST, &self.authority);
        if json { builder = builder.header(header::CONTENT_TYPE, "application/json"); }
        if let Some(auth) = &self.auth { builder = builder.header(header::AUTHORIZATION, auth); }
        if let Some(etag) = version { builder = builder.header(header::IF_MATCH, etag); }
        let request = builder.body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
            .map_err(|_| Error::InvalidArgument)?;
        tokio::time::timeout(self.timeout, async {
            let socket = TcpStream::connect((self.host.as_str(), self.port)).await.map_err(|_| Error::Unavailable)?;
            match &self.tls {
                Some((connector, name)) => {
                    let tls = connector.connect(name.clone(), socket).await.map_err(|_| Error::Tls)?;
                    exchange(tls, request).await
                }
                None => exchange(socket, request).await,
            }
        }).await.map_err(|_| Error::Timeout)?
    }
}

async fn exchange(io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static, request: Request<Full<Bytes>>) -> Result<Reply> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await
        .map_err(|_| Error::Unavailable)?;
    // JoinSet aborts its driver on a caller cancellation or deadline, including mid-body.
    let mut driver = JoinSet::new();
    driver.spawn(connection);
    let response = sender.send_request(request).await.map_err(|_| Error::InvalidResponse)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Error::Unauthorized(response.status().as_u16())),
        StatusCode::NOT_FOUND => return Err(Error::NotFound),
        StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED => return Err(Error::Conflict(response.status().as_u16())),
        StatusCode::PAYLOAD_TOO_LARGE => return Err(Error::TooLarge),
        code => return Err(Error::Rejected(code.as_u16())),
    }
    let mut versions = response.headers().get_all(header::ETAG).iter();
    let etag = versions.next().cloned().filter(|_| versions.next().is_none());
    let data = Limited::new(response.into_body(), LIMIT).collect().await.map_err(|e| {
        if e.is::<http_body_util::LengthLimitError>() { Error::TooLarge } else { Error::InvalidResponse }
    })?.to_bytes();
    Ok(Reply { data, etag })
}

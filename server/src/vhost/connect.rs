//! HTTP virtual hosts pass CONNECT to a registered backend. The backend owns
//! the status line, including a possible refusal, and may need to read early
//! bytes before it sends anything. A normal Hyper 2xx upgrade would emit a
//! second response and keep those bytes buffered until the handshake ends.
use super::{error, not_found, Body, Config, Credentials, Dialer, Routes};
use anyhow::Result;
use hyper::{
    body::Bytes,
    header, Request, Response, StatusCode, Version,
};
use std::{fmt, net::SocketAddr, sync::Arc};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::compat::FuturesAsyncReadCompatExt;

// A typed service exit allows HTTP/1 to return its socket and all unread bytes
// without writing response headers. Never include the credentials in Debug.
pub(super) struct Handoff {
    dial: Arc<Dialer>,
    version: Version,
    head: Vec<u8>,
}

impl fmt::Debug for Handoff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HTTP CONNECT handoff")
    }
}
impl fmt::Display for Handoff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}
impl std::error::Error for Handoff {}

fn reject(code: StatusCode, h2: bool) -> Response<Body> {
    let mut response = error(code);
    if !h2 {
        response.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
    }
    response
}

pub(super) async fn prepare<B>(
    req: Request<B>,
    routes: &Routes,
    cfg: &Config,
) -> Result<Response<Body>, Handoff> {
    let h2 = req.version() == Version::HTTP_2;
    let bad = || Ok(reject(StatusCode::BAD_REQUEST, h2));
    let Some(authority) = req.uri().authority() else {
        return bad();
    };
    let headers = req.headers();
    if req.uri().scheme().is_some()
        || req.uri().path_and_query().is_some()
        || authority.as_str().contains('@')
        || authority.port_u16().is_none_or(|p| p == 0)
        || headers.get_all(header::HOST).iter().count() > 1
        || headers.get_all(header::PROXY_AUTHORIZATION).iter().count() > 1
    {
        return bad();
    }
    let proxy_header = headers.get(header::PROXY_AUTHORIZATION);
    let proxy_auth = Credentials::parse(proxy_header);
    // A direct credential is a routing hint only. It cannot satisfy proxy auth.
    let hint = if proxy_header.is_none() {
        Credentials::parse(headers.get(header::AUTHORIZATION))
    } else {
        None
    };
    let user = proxy_auth
        .as_ref()
        .or(hint.as_ref())
        .and_then(Credentials::user)
        .unwrap_or("");
    let route = routes.find(false, authority.host(), b"", user);
    if route
        .as_ref()
        .is_some_and(|r| !r.policy.permits(proxy_auth.as_ref()))
    {
        let mut response = reject(StatusCode::PROXY_AUTHENTICATION_REQUIRED, h2);
        response.headers_mut().insert(
            header::PROXY_AUTHENTICATE,
            header::HeaderValue::from_static("Basic realm=\"Restricted\""),
        );
        return Ok(response);
    }
    if headers.contains_key(header::TRANSFER_ENCODING)
        || headers
            .get(header::CONTENT_LENGTH)
            .is_some_and(|v| !v.as_bytes().iter().all(|&b| b == b'0'))
    {
        return bad();
    }
    // frps v0.72.0 requires an HTTP/1 Hijacker after authentication.
    if h2 {
        return Ok(error(StatusCode::INTERNAL_SERVER_ERROR));
    }
    let Some(dial) = route.and_then(|r| r.backends.choose()) else {
        let mut response = not_found::response(&cfg.custom_404_page, &cfg.log).await;
        response.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
        return Ok(response);
    };
    // Construct exactly one Host from the request target. Preserve the
    // original proxy credential for the registered CONNECT handler, as frps
    // does. Regular HTTP requests continue to strip proxy credentials.
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n").into_bytes();
    for (name, value) in headers {
        if matches!(
            *name,
            header::HOST | header::CONTENT_LENGTH | header::TRANSFER_ENCODING | header::TRAILER
        ) {
            continue;
        }
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    if head.len() > 65536 {
        return Ok(reject(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE, false));
    }
    Err(Handoff {
        dial,
        version: req.version(),
        head,
    })
}

pub(super) struct Tunnel {
    source: crate::work::Source,
    work: crate::work::Meter,
    _scope: crate::work::StreamScope,
}

impl Handoff {
    pub(super) async fn begin(&self, peer: SocketAddr, early: Bytes) -> Result<Option<Tunnel>> {
        // There is no outbound dial to the requested authority. The work
        // stream always belongs to the route chosen before this handoff.
        let flow = crate::work::HttpFlow::Connect(self.version);
        let Ok((work, scope)) = self.dial.open_http(peer, flow).await else {
            return Ok(None);
        };
        let mut work = work.compat();
        self.dial
            .write_payload(async {
                work.write_all(&self.head).await?;
                work.write_all(&early).await?;
                work.flush().await?;
                Ok(())
            })
            .await?;
        Ok(Some(Tunnel {
            source: self.dial.pool.source.clone(),
            work: work.into_inner(),
            _scope: scope,
        }))
    }
}

pub(super) async fn relay(
    mut visitor: impl AsyncRead + AsyncWrite + Unpin,
    tunnel: Option<Tunnel>,
) -> Result<()> {
    let Some(tunnel) = tunnel else {
        visitor
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    };
    let mut work = tunnel.work.compat();
    tokio::select! {
        _ = tunnel.source.closed() => {}
        result = tokio::io::copy_bidirectional(&mut visitor, &mut work) => { result?; }
    }
    Ok(())
}

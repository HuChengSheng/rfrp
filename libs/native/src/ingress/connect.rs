//! CONNECT is a selector for an operator-owned route. The requested authority
//! is never resolved or dialed. Only the agent knows the fixed destination.
use super::{domain, http::authenticated, Router, Stream, HEAD};
use anyhow::Context;
use http_body_util::Empty;
use hyper::{
    body::{Bytes, Incoming},
    header,
    http::uri::Authority,
    server::conn::http1,
    service::service_fn,
    upgrade::{OnUpgrade, Upgraded},
    Method, Request, Response, StatusCode, Version,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{convert::Infallible, net::SocketAddr, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::oneshot,
    time::timeout,
};

/// Owned by the existing work queue. Dropping a failed or withdrawn assignment
/// cancels the response instead of telling the visitor a tunnel is ready.
pub(crate) struct Pending {
    pub local: SocketAddr,
    ready: oneshot::Sender<()>,
    upgrade: OnUpgrade,
}

impl Pending {
    pub(crate) async fn accept(self) -> anyhow::Result<TokioIo<Upgraded>> {
        self.ready
            .send(())
            .map_err(|_| anyhow::anyhow!("CONNECT visitor left"))?;
        let stream = timeout(HEAD, self.upgrade)
            .await
            .context("CONNECT upgrade timed out")??;
        Ok(TokioIo::new(stream))
    }
}

fn destination(req: &Request<Incoming>) -> Result<(String, u16), StatusCode> {
    if req.method() != Method::CONNECT {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let bad = StatusCode::BAD_REQUEST;
    if req.version() != Version::HTTP_11
        || req.uri().scheme().is_some()
        || req.uri().path_and_query().is_some()
        || [
            header::CONTENT_LENGTH,
            header::TRANSFER_ENCODING,
            header::UPGRADE,
            header::EXPECT,
        ]
        .iter()
        .any(|h| req.headers().contains_key(h))
    {
        return Err(bad);
    }
    let authority = req.uri().authority().ok_or(bad)?;
    let port = authority.port_u16().filter(|p| *p != 0).ok_or(bad)?;
    let host = domain(authority.host()).map_err(|_| bad)?;
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let declared = hosts
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<Authority>().ok())
        .ok_or(bad)?;
    if hosts.next().is_some() || authority.as_str().contains('@') || declared != *authority {
        return Err(bad);
    }
    Ok((host, port))
}

async fn dispatch(
    req: Request<Incoming>,
    router: &Router,
    peer: SocketAddr,
    local: SocketAddr,
) -> Result<(), StatusCode> {
    let (host, port) = destination(&req)?;
    // An exact hostname owns all its ports. Do not fall through to a less
    // specific wildcard if this port isn't authorized or the owner is offline.
    let table = router.table();
    let group = table
        .routes(&host)
        .and_then(|paths| paths.iter().find(|(_, g)| g.connect_port == Some(port)))
        .map(|(_, group)| group)
        .ok_or(StatusCode::NOT_FOUND)?;
    if let Some(auth) = &group.auth {
        if !authenticated(req.headers(), header::PROXY_AUTHORIZATION, auth) {
            return Err(StatusCode::PROXY_AUTHENTICATION_REQUIRED);
        }
    }
    let tx = group
        .choose(peer.ip())
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    drop(table);
    let (ready, result) = oneshot::channel();
    let pending = Pending {
        local,
        ready,
        upgrade: hyper::upgrade::on(req),
    };
    tx.try_send((Stream::Connect(pending), peer))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    timeout(HEAD, result)
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

fn response(result: Result<(), StatusCode>) -> Response<Empty<Bytes>> {
    let mut res = Response::new(Empty::new());
    if let Err(status) = result {
        *res.status_mut() = status;
        res.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("close"),
        );
        if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
            res.headers_mut().insert(
                header::PROXY_AUTHENTICATE,
                header::HeaderValue::from_static("Basic realm=\"rfrp\""),
            );
        } else if status == StatusCode::METHOD_NOT_ALLOWED {
            res.headers_mut()
                .insert(header::ALLOW, header::HeaderValue::from_static("CONNECT"));
        }
    }
    res
}

pub(super) async fn serve(
    socket: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    router: Arc<Router>,
    peer: SocketAddr,
    local: SocketAddr,
) -> anyhow::Result<()> {
    let service = service_fn(move |req| {
        let router = router.clone();
        async move { Ok::<_, Infallible>(response(dispatch(req, &router, peer, local).await)) }
    });
    // Hyper keeps any application bytes read alongside the request headers
    // inside Upgraded. Never forward the proxy request or its credentials.
    let conn = http1::Builder::new()
        .keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD)
        .max_buf_size(32 * 1024)
        .serve_connection(TokioIo::new(socket), service)
        .with_upgrades();
    timeout(HEAD * 3, conn).await??;
    Ok(())
}

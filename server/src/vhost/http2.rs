//! HTTP/2 virtual host routing and optional WebSocket handoff.
use super::{connect, error, interim, websocket, Body, Config, Dialer, Routes, TIMEOUT};
use anyhow::{Context, Result};
use h2::{server::SendResponse, RecvStream};
use http_body_util::{BodyExt, Empty};
use hyper::{body::Bytes, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rfrp_http::http2;
pub(super) use rfrp_http::http2::send_chunk;
use std::{net::SocketAddr, sync::Arc};
use tokio::{sync::{mpsc, OwnedSemaphorePermit}, time::{timeout, Instant}};

#[derive(Clone)]
pub(super) struct Tunnel {
    pub up: hyper::upgrade::OnUpgrade,
    pub dial: Arc<Dialer>,
    pub scope: Arc<crate::work::StreamScope>,
}

#[derive(Clone)]
struct Connection {
    peer: SocketAddr,
    routes: Routes,
    config: Arc<Config>,
    slot: Arc<OwnedSemaphorePermit>,
    sni: Option<Arc<str>>,
}

pub(super) async fn serve(
    socket: impl frp_wire::websocket::TransportIo + 'static,
    peer: SocketAddr,
    routes: Routes,
    config: Arc<Config>,
    slot: Arc<OwnedSemaphorePermit>,
    sni: Option<Arc<str>>,
    deadline: Instant,
) -> Result<()> {
    let allow_connect = config.rfrp_h2_websocket;
    let ctx = Connection { peer, routes, config, slot, sni };
    http2::serve(socket, deadline, allow_connect,
        |req, respond| handle(req, respond, ctx.clone()),
        |e| ctx.config.log.debug(format_args!("HTTP/2 stream ended: {e}"))).await
}

async fn route(
    req: Request<RecvStream>,
    ctx: Connection,
    hints: mpsc::Sender<Response<()>>,
    websocket_input: &mut Option<RecvStream>,
) -> Response<Body> {
    let req = if let Some(protocol) = req.extensions().get::<h2::ext::Protocol>() {
        if !ctx.config.rfrp_h2_websocket || protocol.as_str() != "websocket" {
            return error(StatusCode::NOT_IMPLEMENTED);
        }
        if !websocket::validate(&req) {
            return error(StatusCode::BAD_REQUEST);
        }
        // The DATA frames are tunnel bytes. Keep them away from the
        // HTTP/1.1 handshake until the backend's 101 has been verified.
        req.map(|recv| {
            *websocket_input = Some(recv);
            Empty::<Bytes>::new().map_err(|never| match never {}).boxed_unsync()
        })
    } else if req.method() == Method::CONNECT {
        if ctx.sni.is_some() { return error(StatusCode::METHOD_NOT_ALLOWED); }
        return connect::prepare(req, &ctx.routes, &ctx.config).await
            .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR));
    } else {
        match http2::upload(req, &hints) {
            Ok(req) => req.map(BodyExt::boxed_unsync),
            Err(_) => return error(StatusCode::BAD_REQUEST),
        }
    };
    super::request(req, ctx.peer, ctx.routes, &ctx.config, ctx.slot, ctx.sni.as_deref(),
                   Some(interim::Target::Http2(hints))).await
}

async fn handle(req: Request<RecvStream>, mut respond: SendResponse<Bytes>, ctx: Connection) -> Result<()> {
    let head = req.method() == Method::HEAD;
    let mut websocket_input = None;
    let Some(mut response) = http2::response(&mut respond,
        |tx| route(req, ctx, tx, &mut websocket_input)).await? else { return Ok(()) };
    let tunnel = response.extensions_mut().remove::<Tunnel>();
    let Some((send,body)) = http2::start(&mut respond, response, head, tunnel.is_some())? else { return Ok(()) };
    if let Some(Tunnel { up, dial, scope }) = tunnel {
        let recv = websocket_input.context("missing WebSocket input")?;
        drop(body);
        return tokio::select! {
            _ = dial.pool.session_closed() => Ok(()),
            result = async {
                let backend = timeout(TIMEOUT, up).await??;
                scope.upgraded();
                websocket::relay(recv, send, TokioIo::new(backend)).await
            } => result,
        };
    }
    http2::finish(send, body).await
}

use crate::admin::State;
mod resources;
mod console;
mod releases;
mod auth;
mod ui;
use anyhow::{Context, Result};
use frp_wire::websocket::BoxedIo;
use http_body_util::Full;
use hyper::{body::{Bytes, Incoming}, header, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rfrp_native::web_auth::{Accounts, Role};
use rfrp_http::{DashboardAssets, ManagementBody};
use crate::web_config::WebServer;
use serde_json::{json, Value};
use std::{collections::BTreeMap, convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet, time::timeout};
use tokio_rustls::TlsAcceptor;

impl WebServer {
    pub fn acceptor(&self) -> Result<Option<TlsAcceptor>> {
        if self.port != 0 { DashboardAssets::open(&self.assets_dir)?; }
        Ok(self.identity()?.map(|(tls, _)| tls))
    }
    fn identity(&self) -> Result<Option<(TlsAcceptor, rfrp_native::tls::Certificate)>> {
        let Some(tls) = self.tls.as_ref().filter(|_| self.port != 0) else { return Ok(None) };
        let chain = rfrp_native::tls::certificates(&tls.cert_file)?;
        let active = rfrp_native::tls::Certificate::from_chain(&chain, false)?;
        let (acceptor, _) = rfrp_native::tls::visitor_acceptor(chain,
            rfrp_native::tls::private_key(&tls.key_file)?, Some(false))?;
        Ok(Some((acceptor, active)))
    }
    pub async fn bind(&self) -> Result<Option<Listener>> {
        if self.port == 0 { return Ok(None); }
        let (tls, certificate) = self.identity()?.unzip();
        let assets = DashboardAssets::open(&self.assets_dir)?;
        let socket = TcpListener::bind((self.host(),self.port)).await
            .with_context(|| format!("cannot bind gateway dashboard at {}:{}. Check the local interface and port availability", self.host(), self.port))?;
        let auth = if let Some(hash) = &self.password_hash {
            Some(Access::Hash(rfrp_native::web_auth::HashedAdmin::new(&self.user, hash)?))
        } else {
            Accounts::configured(&self.user, &self.password, self.viewer.as_ref())?.map(Access::Basic)
        };
        let auth = auth.map(|access| auth::Console::new(access, self.session_minutes, socket.local_addr()?.port(), tls.is_some()))
            .transpose()?.map(Arc::new);
        Ok(Some(Listener { socket, tls, certificate, auth, assets }))
    }
}

enum Access {
    Basic(Accounts),
    Hash(rfrp_native::web_auth::HashedAdmin),
}

pub struct Listener {
    assets: Option<DashboardAssets>,
    socket: TcpListener,
    tls: Option<TlsAcceptor>,
    auth: Option<Arc<auth::Console>>,
    pub(crate) certificate: Option<rfrp_native::tls::Certificate>,
}
type Reply = Response<ManagementBody>;

fn reply(code: StatusCode, bytes: Bytes) -> Reply {
    let mut r = Response::new(ManagementBody::Left(Full::new(bytes)));
    *r.status_mut() = code;
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    r.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
    r
}
fn failure(code: StatusCode, message: &str) -> Reply {
    reply(code, json!({"Code":code.as_u16(),"Msg":message}).to_string().into())
}
fn query_part(s: &str) -> Option<String> {
    percent_encoding::percent_decode_str(&s.replace('+'," ")).decode_utf8().ok().map(|s| s.into_owned())
}

fn valid_escapes(s: &str) -> bool {
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' && !(bytes.next().is_some_and(|c| c.is_ascii_hexdigit()) &&
                           bytes.next().is_some_and(|c| c.is_ascii_hexdigit())) {
            return false;
        }
    }
    true
}

// Rendering a compatibility list may require walking every retained mapping.
// Keep the permit in the worker even if the requesting connection goes away.
async fn render_list(
    slots: &Arc<Semaphore>,
    render: impl FnOnce() -> Reply + Send + 'static,
) -> Reply {
    let Ok(slot) = slots.clone().acquire_owned().await else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "dashboard stopping");
    };
    tokio::task::spawn_blocking(move || {
        let _permit = slot;
        render()
    }).await.unwrap_or_else(|_| failure(StatusCode::INTERNAL_SERVER_ERROR, "dashboard query failed"))
}

#[expect(clippy::too_many_arguments, reason = "request authorization uses per-connection addresses and TLS state alongside shared dashboard resources")]
async fn handle(req: Request<Incoming>, state: &State, info: &Arc<Value>, auth: Option<&auth::Console>,
                assets: Option<&DashboardAssets>,
                local: SocketAddr, peer: std::net::IpAddr, secure: bool, slots: &Arc<Semaphore>, history: &console::Samples) -> Result<Reply, Infallible> {
    if req.uri().path() == "/healthz" && req.method() == Method::GET {
        return Ok(reply(StatusCode::OK, Bytes::new()));
    }
    let path = req.uri().path();
    let console_api = path.starts_with("/console/api/");
    let custom = assets.is_some_and(|a| a.handles(path));
    let viewer = if let Some(accounts) = auth {
        if !custom && req.method() == Method::GET && !req.headers().contains_key(header::AUTHORIZATION) {
            if let Some(page) = console::public(path, auth::accepts_html(&req)) {
                return Ok(page);
            }
        }
        if auth::is_endpoint(path) {
            return Ok(accounts.handle(req, peer).await);
        }
        let Some(role) = accounts.authorize(&req).await else {
            if console_api {
                return Ok(failure(StatusCode::UNAUTHORIZED, "sign in required"));
            }
            let mut r = reply(StatusCode::UNAUTHORIZED,Bytes::new());
            r.headers_mut().insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Basic realm=\"Restricted\""));
            return Ok(r);
        };
        role == Role::Viewer
    } else {
        // Anonymous access is bound to loopback; require a local Host as well.
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        let default_port = if secure { 443 } else { 80 };
        let authority = if local.port() == default_port && host.parse::<hyper::http::uri::Authority>()
            .is_ok_and(|a| a.port().is_none()) { format!("{host}:{default_port}") } else { host.to_owned() };
        if authority != local.to_string() && !authority.eq_ignore_ascii_case(&format!("localhost:{}",local.port())) {
            return Ok(failure(StatusCode::FORBIDDEN,"unexpected management host"));
        }
        if req.method() == Method::GET && path == auth::SESSION {
            return Ok(reply(StatusCode::OK, Bytes::from_static(br#"{"mode":"open"}"#)));
        }
        false
    };
    let uri = req.uri();
    if let Some(tail) = uri.path().strip_prefix("/api/rfrp/v2/") {
        if req.method() != Method::GET {
            return Ok(failure(if viewer { StatusCode::FORBIDDEN } else { StatusCode::METHOD_NOT_ALLOWED },
                              "live resources are read-only"));
        }
        if info["mode"] == "frp" && auth.is_none() {
            return Ok(failure(StatusCode::FORBIDDEN, "frp live resources require management credentials"));
        }
        return Ok(resources::live(tail, uri, state, info));
    }
    let native_read = info["mode"] == "native"
        && uri.path().strip_prefix("/api/rfrp/v1/").and_then(resources::view).is_some();
    if viewer && (req.method() != Method::GET || !(native_read || viewer_route(uri.path()))) {
        return Ok(failure(StatusCode::FORBIDDEN, "viewer access is read-only"));
    }
    let is_cleanup = info["mode"] == "frp" &&
        ((req.method() == Method::DELETE && uri.path() == "/api/proxies") ||
         (req.method() == Method::POST && uri.path() == "/api/v2/system/prune"));
    if req.method() != Method::GET && !is_cleanup {
        return Ok(failure(StatusCode::METHOD_NOT_ALLOWED,"unsupported method"));
    }
    if let Some(assets) = assets.filter(|a| !viewer && a.handles(uri.path())) {
        return Ok(assets.serve(req).await);
    }
    if let Some(page) = console::public(uri.path(), auth::accepts_html(&req)) {
        return Ok(page);
    }
    if uri.path() == "/console/api/release" && uri.query().is_none() {
        let refresh = req.headers().get("x-rfrp-check-release").is_some_and(|v| v == "1");
        return Ok(releases::status(refresh).await);
    }
    if matches!(uri.path(), "/" | "/ui" | "/ui/" | "/console") || uri.path().starts_with("/console/") {
        return Ok(console::handle(uri, state, info, auth.is_some(), viewer, history));
    }
    if req.uri().path() == "/metrics" && info["enablePrometheus"] == true {
        let state = state.clone();
        return Ok(render_list(slots, move || {
            let mut res = reply(StatusCode::OK,state.prometheus_text().into());
            res.headers_mut().insert(header::CONTENT_TYPE,header::HeaderValue::from_static(rfrp_native::metrics::CONTENT_TYPE));
            res
        }).await);
    }
    if is_cleanup {
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        let origin = format!("{}://{host}", if secure { "https" } else { "http" });
        if !req.headers().get_all(header::ORIGIN).iter().all(|v| v.to_str().is_ok_and(|v| v.eq_ignore_ascii_case(&origin))) ||
            req.headers().get("sec-fetch-site").is_some_and(|v| v != "same-origin" && v != "none") {
            return Ok(failure(StatusCode::FORBIDDEN,"cross-origin management request"));
        }
    }
    if req.uri().path().starts_with("/ui/") {
        return Ok(ui::page(req.uri(), state, info, auth.is_some() && !viewer));
    }
    if info["mode"] == "native" {
        if let Some(tail) = uri.path().strip_prefix("/api/rfrp/v1/") {
            return Ok(resources::read(tail, uri, state, info));
        }
    }
    if info["mode"] != "frp" { return Ok(failure(StatusCode::NOT_FOUND,"unknown management route")); }
    let uri = req.uri().clone();
    if !is_cleanup && (matches!(uri.path(), "/api/v2/users" | "/api/v2/clients" | "/api/v2/proxies")
        || uri.path().starts_with("/api/") && !uri.path().starts_with("/api/v2/"))
    {
        let state = state.clone();
        let info = info.clone();
        return Ok(render_list(slots, move || {
            let Ok(response) = compat_response(&uri, &state, &info, false, viewer);
            response
        }).await);
    }
    compat_response(&uri, state, info, is_cleanup, viewer)
}

fn viewer_route(path: &str) -> bool {
    if matches!(path, "/" | "/ui" | "/ui/" | "/ui/site.css" | "/console") || path.starts_with("/console/") ||
       path.strip_prefix("/ui/").and_then(resources::view).is_some() {
        return true;
    }
    let Some(tail) = path.strip_prefix("/api/") else { return false };
    let segments: Vec<_> = tail.split('/').collect();
    matches!(segments.as_slice(),
        ["serverinfo"] | ["clients"] | ["clients", _] | ["proxy", _] | ["proxy", _, _] |
        ["proxies", _] | ["traffic", _] | ["v2","system","info"] | ["v2","users"] |
        ["v2","clients"] | ["v2","clients", _] | ["v2","proxies"] | ["v2","proxies", _] |
        ["v2","proxies", _, "traffic"])
}

// Viewer access is for live status and history. Drop the configuration
// (including arbitrary metadata/annotations) from both list and detail rows.
fn viewer_status(value: &mut Value) {
    let Some(object) = value.as_object_mut() else { return };
    object.remove("conf");
    object.remove("spec");
    for key in ["items", "proxies"] {
        if let Some(rows) = object.get_mut(key).and_then(Value::as_array_mut) {
            for row in rows {
                if let Some(fields) = row.as_object_mut() {
                    fields.remove("conf");
                    fields.remove("spec");
                }
            }
        }
    }
}

fn compat_response(uri: &hyper::Uri, state: &State, info: &Value, is_cleanup: bool, viewer: bool) -> Result<Reply, Infallible> {
    let v2 = uri.path().strip_prefix("/api/v2/");
    let mut query = BTreeMap::new();
    for part in uri.query().unwrap_or("").split('&').filter(|s| !s.is_empty()) {
        // Go URL.Query keeps the valid pairs when another pair cannot be decoded.
        if v2.is_some() && (part.contains(';') || !valid_escapes(part)) { continue; }
        let (k,v) = part.split_once('=').unwrap_or((part,""));
        let (Some(k),Some(v)) = (query_part(k),query_part(v)) else { return Ok(failure(StatusCode::BAD_REQUEST,"invalid query")); };
        query.entry(k).or_insert(v);
    }
    if let Some(path) = v2 {
        if !valid_escapes(path) { return Ok(failure(StatusCode::BAD_REQUEST,"invalid path")); }
        let result = if is_cleanup {
            match query.get("type").map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("offline_proxies") => {
                    let (cleared,total) = state.prune_offline(Duration::ZERO);
                    Ok(json!({"type":"offline_proxies","cleared":cleared,"total":total}))
                }
                None | Some("") => Err((StatusCode::BAD_REQUEST,"type is required".into())),
                _ => Err((StatusCode::BAD_REQUEST,"type must be one of offline_proxies".into())),
            }
        } else { crate::admin::dashboard::v2::read(state,path,&query,info) };
        let (code, msg, mut data) = match result {
            Ok(data) => (StatusCode::OK,"success".to_owned(),data),
            Err((code,msg)) => (code,msg,Value::Null),
        };
        if viewer { viewer_status(&mut data); }
        return Ok(reply(code,json!({"code":code.as_u16(),"msg":msg,"data":data}).to_string().into()));
    }
    if is_cleanup {
        if query.get("status").map(String::as_str) != Some("offline") {
            return Ok(failure(StatusCode::BAD_REQUEST, "status only support offline"));
        }
        state.prune_offline(Duration::ZERO);
        return Ok(reply(StatusCode::OK, json!({"Code":200,"Msg":"success"}).to_string().into()));
    }
    let path = percent_encoding::percent_decode_str(uri.path()).decode_utf8();
    let Ok(path) = path else { return Ok(failure(StatusCode::BAD_REQUEST,"invalid path")); };
    let parts: Vec<_> = path.split('/').collect();
    let value = match parts.as_slice() {
        ["","api","serverinfo"] => Some(state.web_info(info)),
        ["","api","clients"] => state.web_clients(&query),
        ["","api","clients",key] => {
            match state.web_client(key, query.get("user")) {
                Ok(Some(v)) => Some(v),
                Ok(None) => return Ok(failure(StatusCode::NOT_FOUND,&format!("client {key} not found"))),
                Err(message) => return Ok(failure(StatusCode::CONFLICT, message)),
            }
        }
        ["","api","proxy",typ] => state.web_proxies(Some(typ),None),
        ["","api","proxy",typ,name] => state.web_proxies(Some(typ),Some(name)),
        ["","api","proxies",name] => state.web_proxies(None,Some(name)),
        ["","api","traffic",name] => state.web_traffic(name),
        _ => return Ok(failure(StatusCode::NOT_FOUND,"unknown management route")),
    };
    Ok(match value {
        Some(mut v) => {
            if viewer { viewer_status(&mut v); }
            reply(StatusCode::OK,v.to_string().into())
        }
        None => failure(StatusCode::NOT_FOUND,"no proxy info found"),
    })
}

pub async fn serve(web: Option<Listener>, state: State, info: Value) -> Result<()> {
    let Some(web) = web else { return std::future::pending().await };
    let info = Arc::new(info);
    let slots = Arc::new(Semaphore::new(2));
    let history = console::Samples::default();
    let mut sample = tokio::time::interval(Duration::from_secs(5));
    sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = sample.tick() => {
                state.expire_connection_details();
                history.push(state.console_counts());
            }
            accepted = web.socket.accept(), if tasks.len() < 32 => {
                let history = history.clone();
                let Ok((socket,peer)) = accepted else { tokio::time::sleep(Duration::from_millis(100)).await; continue };
                let (tls, auth, state, info) = (web.tls.clone(),web.auth.clone(),state.clone(),info.clone());
                let assets = web.assets.clone();
                let slots = slots.clone();
                tasks.spawn(async move {
                    let _ = timeout(Duration::from_secs(30), async {
                        let local = socket.local_addr()?;
                        let secure = tls.is_some();
                        let io: BoxedIo = match tls {
                            Some(tls) => Box::new(tls.accept(socket).await?), None => Box::new(socket),
                        };
                        let service = hyper::service::service_fn(|r| handle(r,&state,&info,auth.as_deref(),assets.as_ref(),local,peer.ip(),secure,&slots,&history));
                        hyper::server::conn::http1::Builder::new().keep_alive(false).max_buf_size(16*1024)
                            .serve_connection(TokioIo::new(io),service).await?;
                        Ok::<(),anyhow::Error>(())
                    }).await;
                });
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
}

#[cfg(test)]
mod stats_lifecycle {
    use super::*;

    #[tokio::test]
    async fn cancelled_request_keeps_its_render_slot_until_worker_exits() {
        let slots = Arc::new(Semaphore::new(1));
        let (started, active) = tokio::sync::oneshot::channel();
        let (release, done) = std::sync::mpsc::channel();
        let request = tokio::spawn({
            let slots = slots.clone();
            async move {
                render_list(&slots, move || {
                    started.send(()).unwrap();
                    done.recv_timeout(Duration::from_secs(3)).unwrap();
                    reply(StatusCode::OK, Bytes::new())
                }).await
            }
        });
        timeout(Duration::from_secs(2), active).await.unwrap().unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(slots.available_permits(), 0);
        let mut waiting = Box::pin(render_list(&slots, || reply(StatusCode::OK, Bytes::new())));
        assert!(futures::poll!(&mut waiting).is_pending());
        release.send(()).unwrap();
        assert_eq!(timeout(Duration::from_secs(2), waiting).await.unwrap().status(), StatusCode::OK);
        assert_eq!(slots.available_permits(), 1);
    }
}

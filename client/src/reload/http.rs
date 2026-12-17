//! HTTP authorization, method checks and routing. File, Store and runtime
//! changes are delegated only after the access checks have succeeded.
use super::{changes::Rejection, config_file, definition, paths, ui, validate_status, Endpoint, ManagementBody};
use http_body_util::Full;
use hyper::{body::{Bytes, Incoming}, header, Method, Request, Response, StatusCode};
use rfrp_native::web_auth::Role;
use std::{convert::Infallible, net::SocketAddr, time::Duration};
use tokio::sync::oneshot;

fn status_response(status: &crate::status::Status, query: Option<&str>) -> Reply {
    let (mut name, mut kind) = (None, None);
    let bad = || reply(StatusCode::BAD_REQUEST, "invalid status filter");
    for item in query.unwrap_or_default().split('&').filter(|v| !v.is_empty()) {
        let Some((key, raw)) = item.split_once('=') else { return bad() };
        let field = match key {
            "name" if name.is_none() => &mut name,
            "type" if kind.is_none() => &mut kind,
            _ => return bad(),
        };
        if raw.split('%').skip(1).any(|s| !s.as_bytes().get(..2).is_some_and(|b| b.iter().all(u8::is_ascii_hexdigit))) {
            return bad();
        }
        let raw = raw.replace('+', " ");
        let Ok(decoded) = percent_encoding::percent_decode_str(&raw).decode_utf8() else { return bad() };
        *field = Some(decoded.into_owned());
    }
    if validate_status(name.as_deref(), kind.as_deref()).is_err() { return bad(); }
    json_reply(StatusCode::OK, status.filtered_snapshot(name.as_deref(), kind.as_deref()))
}

pub(super) type Reply = Response<ManagementBody>;
pub(super) fn reply(status: StatusCode, message: &'static str) -> Reply {
    let mut r = Response::new(ManagementBody::Left(Full::new(Bytes::from_static(message.as_bytes()))));
    *r.status_mut() = status;
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    r
}

pub(super) fn json_reply(status: StatusCode, value: serde_json::Value) -> Reply {
    let mut r = reply(status, "");
    *r.body_mut() = ManagementBody::Left(Full::new(Bytes::from(value.to_string())));
    r.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
    r
}

pub(super) fn store_error(status: StatusCode, message: &'static str) -> Reply {
    json_reply(status, serde_json::json!({"Code":status.as_u16(),"Msg":message}))
}

impl Endpoint {
    async fn begin_drain(&self, req: &Request<Incoming>) -> Reply {
        if req.method() != Method::POST { return reply(StatusCode::METHOD_NOT_ALLOWED, ""); }
        let Some(ms) = req.uri().query().and_then(|q| q.strip_prefix("timeoutMs="))
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit())).and_then(|s| s.parse::<u64>().ok())
            .filter(|n| (1..=20_000).contains(n)) else {
            return reply(StatusCode::BAD_REQUEST, "expected timeoutMs in 1..20000");
        };
        let (result, finished) = oneshot::channel();
        let (owner, revision) = match self.changes.withdraw().await {
            Ok(value) => value,
            Err(Rejection::Draining) => return reply(StatusCode::CONFLICT, "client is draining"),
            Err(_) => {
                self.stop.cancel();
                return reply(StatusCode::SERVICE_UNAVAILABLE, "client stopped");
            }
        };
        if owner.send(super::DrainRequest { revision, grace: Duration::from_millis(ms), result }).is_err() {
            self.stop.cancel();
            return reply(StatusCode::SERVICE_UNAVAILABLE, "client stopped");
        }
        match finished.await {
            Ok(outcome) => json_reply(StatusCode::OK, serde_json::json!({"outcome":outcome})),
            Err(_) => reply(StatusCode::SERVICE_UNAVAILABLE, "client stopped"),
        }
    }

    pub(super) async fn handle(&self, req: Request<Incoming>, local: SocketAddr) -> Result<Reply, Infallible> {
        if req.uri().path() == "/healthz" { return Ok(reply(StatusCode::OK, "")); }
        // This compatibility endpoint uses GET for a mutation. Accept only
        // requests addressed to the local listener, including the official SDK.
        let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
        let default_authority = format!("{host}:{}", self.default_port);
        let matches_host = |expected: &str| expected.eq_ignore_ascii_case(host) ||
            (local.port() == self.default_port && expected.eq_ignore_ascii_case(&default_authority));
        let scheme = if self.default_port == 443 { "https" } else { "http" };
        let origin = req.headers().get_all(header::ORIGIN);
        let same_origin = origin.iter().all(|v| v.to_str().ok()
            .and_then(|s| s.strip_prefix(scheme)).and_then(|s| s.strip_prefix("://"))
            .is_some_and(matches_host));
        if !(matches_host(&local.to_string()) || self.hosts.iter().any(|h| matches_host(h)))
            || !same_origin
            || req.headers().get("sec-fetch-site").is_some_and(|h| h != "same-origin" && h != "none") {
            return Ok(reply(StatusCode::FORBIDDEN, ""));
        }
        let mut viewer = false;
        if let Some(expected) = &self.auth {
            let Some(role) = expected.authenticate(req.headers()) else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let mut r = reply(StatusCode::UNAUTHORIZED, "");
                r.headers_mut().insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Basic realm=\"Restricted\""));
                return Ok(r);
            };
            // Allow only concrete observations. Some compatible GET methods
            // mutate live state or return configuration and secrets.
            viewer = role == Role::Viewer;
            if viewer && (req.method() != Method::GET || !matches!(req.uri().path(),
                "/" | "/ui" | "/ui/" | "/ui/site.css" | "/ui/proxies" | "/ui/paths"
                | "/ui/datagrams" | "/api/datagrams"
                | "/api/status" | "/api/paths" | "/api/keepalive" | "/api/heartbeat" | "/api/session"
                | "/api/config/status")) {
                return Ok(reply(StatusCode::FORBIDDEN, "viewer access is read-only"));
            }
        } else if !self.loopback_only && !(req.method() == Method::GET && req.uri().path() == "/api/status") {
            // healthz is handled above. Only the existing status API is public
            // on a shared listener without an administrator. GET can mutate
            // state (reload) or disclose configuration (Store, route details).
            return Ok(reply(StatusCode::FORBIDDEN, "remote management requires credentials"));
        }
        if let Some(assets) = self.assets.as_ref().filter(|a| !viewer && a.handles(req.uri().path())) {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            return Ok(assets.serve(req).await);
        }
        if matches!(req.uri().path(), "/" | "/ui") || req.uri().path().starts_with("/ui/") {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            return Ok(ui::page(req.uri(), &self.status, self.changes.snapshot(&self.status)));
        }
        if req.uri().path() == "/api/status" {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            return Ok(status_response(&self.status, req.uri().query()));
        }
        if req.uri().path() == "/api/session" {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            if req.uri().query().is_some() { return Ok(reply(StatusCode::BAD_REQUEST, "unexpected query")); }
            return Ok(json_reply(StatusCode::OK, self.status.session()));
        }
        if req.uri().path() == "/api/heartbeat" {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            if req.uri().query().is_some() { return Ok(reply(StatusCode::BAD_REQUEST, "unexpected query")); }
            return Ok(json_reply(StatusCode::OK, self.status.heartbeat()));
        }
        if req.uri().path() == "/api/keepalive" {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            if req.uri().query().is_some() { return Ok(reply(StatusCode::BAD_REQUEST, "unexpected query")); }
            return Ok(json_reply(StatusCode::OK, self.status.keepalive()));
        }
        if req.uri().path() == "/api/datagrams" {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            return Ok(paths::visitor_page(req.uri().query(), |name, after| self.status.datagrams(name, after)));
        }
        if req.uri().path() == "/api/paths" {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            return Ok(paths::get(&self.status, req.uri().query()));
        }
        if req.uri().path() == "/api/drain" {
            return Ok(self.begin_drain(&req).await);
        }
        if req.uri().path() == "/api/stop" {
            if req.method() != Method::POST { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            self.stop.cancel();
            return Ok(reply(StatusCode::OK, ""));
        }
        if req.uri().path() == "/api/config/status" {
            if req.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")); }
            if req.uri().query().is_some() { return Ok(reply(StatusCode::BAD_REQUEST, "unexpected query")); }
            let data = self.changes.snapshot(&self.status);
            return Ok(json_reply(StatusCode::OK, serde_json::json!(data)));
        }
        if matches!(req.uri().path(), "/api/config" | "/api/config/conditional") {
            return Ok(config_file::handle(self, req).await);
        }
        if let Some((kind, name)) = definition::route(req.uri().path()) {
            return Ok(definition::get(self, req.method(), kind, name).await);
        }
        if req.uri().path().starts_with("/api/store/") {
            return Ok(self.store_request(req).await);
        }
        let reload_dns = req.uri().path() == "/api/reload/dns";
        if !reload_dns && req.uri().path() != "/api/reload" { return Ok(reply(StatusCode::NOT_FOUND, "")); }
        if req.method() != (if reload_dns { Method::POST } else { Method::GET }) {
            return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, ""));
        }
        let strict = if reload_dns {
            match req.uri().query() {
                None | Some("strictConfig=true") => true,
                Some("strictConfig=false") => false,
                _ => return Ok(reply(StatusCode::BAD_REQUEST, "expected strictConfig=true or false")),
            }
        } else { req.uri().query().unwrap_or("").split('&')
            .find_map(|pair| pair.strip_prefix("strictConfig="))
            .is_some_and(|v| matches!(v, "true" | "TRUE" | "True" | "1" | "t" | "T")) };
        Ok(match self.changes.reload(strict, reload_dns).await {
            Ok(()) => reply(StatusCode::OK, ""),
            Err(Rejection::Draining) => reply(StatusCode::CONFLICT, "client is draining"),
            Err(Rejection::Invalid) => reply(StatusCode::BAD_REQUEST, "invalid candidate configuration"),
            Err(Rejection::Restart) => reply(StatusCode::BAD_REQUEST, "changing user, wire protocol, backend reporting, UDP/SUDP session limits, VirtualNet address or Store path requires restart"),
            Err(Rejection::Loader) => reply(StatusCode::INTERNAL_SERVER_ERROR, "configuration loader failed"),
        })
    }
}

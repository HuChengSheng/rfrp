//! Store path decoding and HTTP preconditions. All mutations enter the
//! same write section as configuration saves, reloads and drain.
use super::{json_reply, reply, store_error, Endpoint, Reply};
use crate::store::Kind;
use http_body_util::{BodyExt, Limited};
use hyper::{body::Incoming, header, Method, Request, StatusCode};

impl Endpoint {
    pub(super) async fn store_request(&self, req: Request<Incoming>) -> Reply {
        let tail = req.uri().path().strip_prefix("/api/store/").expect("Store path");
        let (resource,name) = tail.split_once('/').map_or((tail,None), |(r,n)| (r,Some(n)));
        let kind = match resource {
            "proxies" => Kind::Proxy, "visitors" => Kind::Visitor, _ => return reply(StatusCode::NOT_FOUND,""),
        };
        if let Some(raw) = name.and_then(|n| n.strip_suffix("/explain")) {
            if req.method() != Method::GET { return reply(StatusCode::METHOD_NOT_ALLOWED, ""); }
            if req.uri().query().is_some() || raw.is_empty() || raw.contains('/')
                || raw.split('%').skip(1).any(|s| !s.as_bytes().get(..2)
                    .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))) {
                return reply(StatusCode::BAD_REQUEST, "invalid Store query");
            }
            let Ok(name) = percent_encoding::percent_decode_str(raw).decode_utf8() else {
                return reply(StatusCode::BAD_REQUEST, "invalid Store name");
            };
            if name.contains('/') || name.chars().any(char::is_control) {
                return reply(StatusCode::BAD_REQUEST, "invalid Store name");
            }
            let state = self.changes.read().await;
            let Some(source) = state.sources.as_ref() else { return reply(StatusCode::NOT_FOUND, ""); };
            let desired = self.changes.updates.borrow().clone();
            let Some(data) = source.explain(kind, &name, &self.status, &desired) else {
                return reply(StatusCode::NOT_FOUND, "");
            };
            return json_reply(StatusCode::OK, data);
        }
        // The extension-only path keeps a guarded SDK write from silently
        // becoming unconditional if frpc replaces rfrpc between calls.
        let guarded = name.and_then(|s| s.strip_suffix("/conditional"));
        if guarded.is_some() && !matches!(*req.method(), Method::PUT | Method::DELETE) {
            return reply(StatusCode::METHOD_NOT_ALLOWED, "");
        }
        if guarded.is_some() {
            if let Err((code, message)) = super::condition::require(req.headers(), super::condition::Target::Store) {
                return store_error(code, message);
            }
        }
        let name = match guarded.or(name) {
            Some(value) if value.is_empty() || value.contains('/') => return reply(StatusCode::NOT_FOUND,""),
            Some(value) => match percent_encoding::percent_decode_str(value).decode_utf8() {
                Ok(s) => Some(s.into_owned()), Err(_) => return reply(StatusCode::BAD_REQUEST,"invalid name"),
            },
            None => None,
        };
        let method = req.method().clone();
        let mut conditions = hyper::HeaderMap::new();
        for value in req.headers().get_all(header::IF_MATCH) {
            if name.is_none() || !matches!(method, Method::PUT | Method::DELETE) {
                return store_error(StatusCode::BAD_REQUEST, "If-Match requires a Store update or deletion");
            }
            conditions.append(header::IF_MATCH, value.clone());
        }
        let body = if method == Method::POST || method == Method::PUT {
            let Ok(data) = Limited::new(req.into_body(), 1024 * 1024).collect().await else {
                return store_error(StatusCode::PAYLOAD_TOO_LARGE,"invalid Store request body");
            };
            match rfrp_json::parse(&data.to_bytes()) {
                Ok(v) => Some(v),
                Err(e) if e.duplicate => return store_error(StatusCode::BAD_REQUEST,"duplicate JSON member"),
                Err(_) => return store_error(StatusCode::BAD_REQUEST,"invalid Store JSON"),
            }
        } else { None };
        let mut state = if method == Method::GET {
            self.changes.read().await
        } else {
            let Ok(state) = self.changes.write().await else {
                return reply(StatusCode::CONFLICT, "client is draining");
            };
            state
        };
        let updates = self.changes.updates.clone();
        // Carry the lock through persistence and publication, even if the
        // HTTP connection disappears while the blocking operation is running.
        let result = tokio::task::spawn_blocking(move || {
            let store = state.sources.as_mut().ok_or(StatusCode::NOT_FOUND)?;
            if !conditions.is_empty() {
                let current = name.as_deref().and_then(|n| store.tag(kind, n));
                if !super::condition::matches(&conditions, current.as_deref()) {
                    return Err(crate::store::StoreError {
                        code: StatusCode::PRECONDITION_FAILED,
                        message: "Store entry changed, read it again before saving",
                    });
                }
            }
            let response = store.request(&method,kind,name.as_deref(),body,&updates)?;
            let tag = response.as_ref().and_then(|doc| doc["name"].as_str()).and_then(|n| store.tag(kind, n));
            Ok((response, tag))
        }).await;
        match result {
            Ok(Ok((Some(v), tag))) => {
                let mut reply = json_reply(StatusCode::OK, v);
                if let Some(tag) = tag {
                    reply.headers_mut().insert(header::ETAG, tag.parse().expect("quoted Store tag"));
                }
                reply
            }
            Ok(Ok((None, _))) => reply(StatusCode::OK,""),
            Ok(Err(e)) => store_error(e.code,e.message),
            Err(_) => store_error(StatusCode::INTERNAL_SERVER_ERROR,"Store worker failed"),
        }
    }
}

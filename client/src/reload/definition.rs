use super::{json_reply, reply, Endpoint, Reply};
use crate::store::{definition, Kind};
use hyper::{Method, StatusCode};
use serde_json::json;

pub(super) fn route(path: &str) -> Option<(Kind, &str)> {
    let (kind, tail) = path.strip_prefix("/api/proxy/").map(|s| (Kind::Proxy,s))
        .or_else(|| path.strip_prefix("/api/visitor/").map(|s| (Kind::Visitor,s)))?;
    let name = tail.strip_suffix("/config")?;
    (!name.is_empty() && !name.contains('/')).then_some((kind, name))
}

pub(super) async fn get(endpoint: &Endpoint, method: &Method, kind: Kind, encoded: &str) -> Reply {
    if method != Method::GET { return reply(StatusCode::METHOD_NOT_ALLOWED, ""); }
    let Ok(name) = percent_encoding::percent_decode_str(encoded).decode_utf8() else {
        return reply(StatusCode::BAD_REQUEST, "invalid route name");
    };
    if name.contains('/') { return reply(StatusCode::NOT_FOUND, ""); }
    if let Some(block) = endpoint.status.definition(kind, &name) {
        return json_reply(StatusCode::OK, definition(&block, kind, true));
    }
    let state = endpoint.changes.read().await;
    if let Some(block) = state.sources.as_ref().and_then(|source| source.stored_definition(kind, &name)) {
        return json_reply(StatusCode::OK, definition(block, kind, false));
    }
    let resource = match kind { Kind::Proxy => "proxy", Kind::Visitor => "visitor" };
    json_reply(StatusCode::NOT_FOUND, json!({"Code":404, "Msg":format!("{resource} {name:?} not found")}))
}

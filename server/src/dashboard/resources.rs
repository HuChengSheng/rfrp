//! The native API and dashboard use one live view and the same resource IDs.
use super::{failure, reply, Reply};
use crate::admin::{web::{Filters, View}, State};
use hyper::{StatusCode, Uri};
use serde_json::{json, Value};

pub(super) fn view(tail: &str) -> Option<View> {
    let (section, record) = match tail.split_once('/') {
        Some((section, id)) if id.bytes().all(|b| b.is_ascii_digit()) => (section, Some(id.parse().ok()?)),
        Some(_) => return None,
        None => (tail, None),
    };
    match (section, record) {
        ("clients", Some(id)) => Some(View::Client(id)),
        ("clients", None) => Some(View::Clients),
        ("mappings", Some(id)) => Some(View::Mapping(id)),
        ("mappings", None) => Some(View::Mappings),
        ("connections", Some(id)) => Some(View::Connection(id)),
        ("connections", None) => Some(View::Connections),
        ("events", None) => Some(View::Events),
        _ => None,
    }
}

impl Filters {
    pub(super) fn allowed_in(&self, info:&Value) -> bool {
        info["mode"] == "frp" || self.local_name.is_none()
    }

    pub(super) fn from_form(uri: &Uri, view: View) -> Option<Self> {
        Self::parse(uri, view, true, None)
    }

    fn parse(uri: &Uri, view: View, form: bool, mut live: Option<&mut Continuation>) -> Option<Self> {
        let (mut after, mut port) = (None, None);
        let mut port_seen = false;
        let mut client = None;
        let mut user = None;
        let mut local_name = None;
        let mut mapping = None;
        let mut login = None;
        let mut withdrawn = false;
        let mut transport = None;
        let mut proxy_type = None;
        for pair in uri.query().unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=')?;
            if let Some(page) = live.as_deref_mut() {
                match key {
                    "cursor" if !matches!(view, View::Connection(_)) && page.cursor.is_none()
                        && crate::admin::live::valid_cursor(value) => {
                        page.cursor = Some(value.to_owned());
                        continue;
                    }
                    "instance" if page.instance.is_none() && value.len() == 32
                        && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) => {
                        page.instance = Some(value.to_owned());
                        continue;
                    }
                    "cursor" | "instance" | "after" => return None,
                    _ => {}
                }
            }
            if key == "type" && ((live.is_some() && matches!(view, View::Mappings | View::Connections))
                    || (view == View::Events && uri.path() == "/console/api/events")) {
                if proxy_type.is_some() || crate::admin::ProxyType::parse_filter(value).is_err() {
                    return None;
                }
                proxy_type = Some(value.to_owned());
                continue;
            }
            if key == "transport" && (form || live.is_some()) && matches!(view, View::Clients | View::Events) {
                if transport.is_some() || !(form && value.is_empty() || crate::transport::valid_protocol(value)) {
                    return None;
                }
                transport = Some(value.to_owned());
                continue;
            }
            if (key == "client" && client.is_none()
                && (view == View::Events || form && matches!(view, View::Mappings | View::Connections)
                    || live.is_some() && matches!(view, View::Clients | View::Mappings | View::Connections)))
                || (key == "local_name" && (form || live.is_some()) && local_name.is_none()
                    && matches!(view, View::Mappings | View::Connections | View::Events))
                || (key == "user" && (form || live.is_some()) && user.is_none()
                    && matches!(view, View::Clients | View::Mappings | View::Connections | View::Events)) {
                // Reject ambiguous or malformed form fields instead of silently
                // broadening the request to every client.
                if !form && value.is_empty() && key != "user" { return None; }
                let bytes = value.as_bytes();
                for (i, b) in bytes.iter().enumerate() {
                    if *b == b'%' && !bytes.get(i+1..i+3).is_some_and(|x| x.iter().all(u8::is_ascii_hexdigit)) {
                        return None;
                    }
                }
                let raw = value.replace('+', " ");
                let decoded = percent_encoding::percent_decode_str(&raw).decode_utf8().ok()?;
                if key == "user" {
                    user = Some(decoded.into_owned());
                } else if key == "local_name" {
                    if decoded.len() > 512 { return None; }
                    local_name = Some(decoded.into_owned());
                } else {
                    client = Some(decoded.into_owned());
                }
                continue;
            }
            if !value.bytes().all(|b| b.is_ascii_digit()) { return None; }
            match key {
                "withdrawn" if view == View::Connections && value == "1" && !withdrawn => {
                    withdrawn = true;
                }
                "login" if view == View::Events && login.is_none() => {
                    login = Some(value.parse::<u64>().ok().filter(|id| *id > 0)?);
                }
                "mapping" if matches!(view, View::Events | View::Connections) && mapping.is_none() => {
                    mapping = Some(value.parse::<u64>().ok().filter(|id| *id > 0)?);
                }
                "after" if after.is_none() && (form || !matches!(view, View::Connection(_))) => {
                    after = Some(value.parse().ok()?);
                }
                "port" if matches!(view, View::Mappings | View::Connections) && !port_seen => {
                    port_seen = true;
                    // Submitting the empty HTML search form resets the filter.
                    if form && value.is_empty() { continue; }
                    port = Some(value.parse::<u16>().ok().filter(|p| *p > 0)?);
                }
                _ => return None,
            }
        }
        let transport = transport.filter(|s| !s.is_empty());
        let local_name = local_name.filter(|s| !s.is_empty());
        if (mapping.is_some() || local_name.is_some() || proxy_type.is_some()) && transport.is_some() { return None; }
        Some(Self { after: after.unwrap_or(0), port, client: client.filter(|s| !s.is_empty()),
                    user, local_name, mapping, login, withdrawn, transport, proxy_type })
    }
}

// Registry records also serve the local IPC interface. Newly added IPC
// fields must not automatically become remotely visible.
fn public_pool(fields: &mut serde_json::Map<String, Value>) {
    if let Some(policy) = fields.get_mut("pool_policy") {
        if let Some(policy) = policy.as_object_mut() {
            policy.retain(|key, value| match key.as_str() {
                "requested" | "revision" => value.is_null() || value.is_u64(),
                "limit" | "limit_revision" => value.is_u64(),
                "dynamic" | "pending" | "automatic" => value.is_boolean(),
                _ => false,
            });
        } else {
            fields.remove("pool_policy");
        }
    }
}

pub(super) fn flow_id(record: &Value) -> Option<&str> {
    record.get("mapping_id")?.as_u64()?;
    record.get("flow_id")?.as_str().filter(|id| {
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn public_account(key: &str, value: &Value) -> bool {
    match key {
        "auth_method" => matches!(value.as_str(), Some("token" | "mtls" | "oidc")),
        "allow_ports" => value.as_array().is_some_and(|ports| ports.len() <= 64 && ports.iter().all(|p|
            p.as_str().is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-')))),
        "allow_ports_truncated" => value.is_boolean(),
        _ => false,
    }
}

fn public_compression(key: &str, value: &Value) -> bool {
    match key {
        "compression" | "provider_compression" | "access_compression" =>
            matches!(value.as_str(), Some("off" | "auto" | "on")),
        "private_path" => matches!(value.as_str(), Some("pending" | "relay" | "direct")),
        "compression_enabled" => value.is_boolean(),
        _ => false,
    }
}

fn public_fields(record: &mut Value) {
    let has_flow = flow_id(record).is_some();
    if let Some(fields) = record.as_object_mut() {
        let account = fields.contains_key("auth_method");
        fields.retain(|k, v| (account && (k == "user" || public_account(k, v)))
            || public_compression(k, v) || (has_flow && k == "flow_id") || matches!(k.as_str(),
            "id" | "client_id" | "run_id" | "since_unix" | "name" | "port" |
            "type" | "proxy" | "mapping_id" | "peer" | "traffic" |
            "pool_policy" | "pool_count" | "idle_work_connections" | "prewarmed_connections" | "on_demand_connections"
        ));
        public_pool(fields);
        if let Some(traffic) = fields.get_mut("traffic").and_then(Value::as_object_mut) {
            traffic.retain(|key, value| value.is_u64() && matches!(
                key.as_str(), "sent_plain" | "received_plain" | "sent_framed" | "received_framed"
            ));
        }
    }
}

pub(super) fn read(tail: &str, uri: &Uri, state: &State, info: &Value) -> Reply {
    let Some(view) = view(tail) else {
        return failure(StatusCode::NOT_FOUND, "unknown resource");
    };
    let Some(filters) = Filters::parse(uri, view, false, None) else {
        return failure(StatusCode::BAD_REQUEST, "invalid resource query");
    };
    let page = state.web_page(view, &filters, info);
    if view == View::Events {
        // Events are a dedicated public DTO, never a copy of a registry row.
        return reply(StatusCode::OK, page.list.to_string().into());
    }
    if page.missing {
        return failure(StatusCode::NOT_FOUND, "resource not found");
    }
    let mut data = if page.list.is_null() {
        json!({"items":[], "next_after":null})
    } else {
        page.list
    };
    // Only the native v1 clients list includes gateway quota totals. Future
    // fields added to the local CLI snapshot must stay local by default.
    data.as_object_mut().unwrap().retain(|key, value| {
        matches!(key.as_str(), "items" | "next_after") ||
            (view == View::Clients && value.is_u64() &&
                matches!(key.as_str(), "native_sessions_used" | "native_session_limit" | "service_limit"))
    });
    for row in data["items"].as_array_mut().expect("resource list") {
        public_fields(row);
    }
    for (key, row) in [("client", page.client), ("mapping", page.mapping), ("connection", page.connection)] {
        let mut row = row.unwrap_or(Value::Null);
        public_fields(&mut row);
        data[key] = row;
    }
    reply(StatusCode::OK, data.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use rfrp_native::session::Events;

    async fn body(reply: Reply) -> Value {
        assert_eq!(reply.status(), StatusCode::OK);
        let bytes = reply.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn native_session_limits_are_specific_to_v1_client_lists() {
        let state = State::default();
        let _session = state.session_with_pool("a", "nas", Default::default());
        let info = json!({"mode":"native"});
        let clients = body(read("clients", &Uri::from_static("/api/rfrp/v1/clients"), &state, &info)).await;
        let mappings = body(read("mappings", &Uri::from_static("/api/rfrp/v1/mappings"), &state, &info)).await;
        let live = body(live("clients", &Uri::from_static("/api/rfrp/v2/clients"), &state, &info)).await;
        assert_eq!(clients["native_sessions_used"], 1);
        assert_eq!(clients["native_session_limit"], rfrp_native::session::PoolStats::SESSION_LIMIT);
        assert_eq!(clients["service_limit"], rfrp_native::session::PoolStats::SERVICE_LIMIT);
        for key in ["native_sessions_used", "native_session_limit", "service_limit"] {
            assert!(mappings.get(key).is_none() && live.get(key).is_none());
        }
        for page in [&clients, &live] {
            let row = &page["items"][0];
            assert_eq!(row["client_id"], "nas");
            assert!(row.get("service_limit").is_none() && row.get("pending_work_requests").is_none());
        }
    }
}

#[derive(Default)]
struct Continuation {
    cursor: Option<String>,
    instance: Option<String>,
}

// Never expose an IPC record as-is. IDs, labels, public ports, protocol
// names and counters are also visible on the read-only management pages.
fn live_fields(record: &mut Value) {
    let has_flow = flow_id(record).is_some();
    if let Some(fields) = record.as_object_mut() {
        fields.retain(|key, v| public_account(key, v) || public_compression(key, v)
            || (has_flow && key == "flow_id") || matches!(key.as_str(),
            "id" | "client_id" | "run_id" | "since_unix" | "user" | "name" | "local_name" | "port" |
            "type" | "proxy" | "mapping_id" | "peer" | "traffic" | "draining" | "closed_unix" |
            "transport_protocol" | "transport_tls" | "wire_protocol" | "multiplexed" |
            "http_version" | "http_kind" | "ssh_auth" | "udp" | "pool_policy" | "routes" | "visitor_client_id" |
            "pool_count" | "idle_work_connections" | "prewarmed_connections" | "on_demand_connections"
        ));
        public_pool(fields);
        if let Some(routes)=fields.get_mut("routes").and_then(Value::as_array_mut) {
            for route in routes {
                *route = pick(route, &["host","path","connect_port","state","balance","weight"]);
            }
        }
        if let Some(udp) = fields.get_mut("udp").and_then(Value::as_object_mut) {
            udp.retain(|key, value| match key.as_str() {
                "active_sources" | "expired_sources" | "dropped_packets" | "rate_limited_packets" | "source_limit" |
                "packet_limit" | "idle_seconds" => value.is_u64(),
                "session_limit" => value.is_u64() || value.is_null(),
                "drops" => value.is_object(),
                _ => false,
            });
            if let Some(drops) = udp.get_mut("drops").and_then(Value::as_object_mut) {
                drops.retain(|key, value| value.is_u64() && crate::udp::is_drop_reason(key));
            }
        }
        if let Some(traffic) = fields.get_mut("traffic").and_then(Value::as_object_mut) {
            traffic.retain(|key, value| value.is_u64() && matches!(key.as_str(),
                "sent_plain" | "received_plain" | "sent_framed" | "received_framed"));
        }
    }
}

pub(super) fn live(tail: &str, uri: &Uri, state: &State, info: &Value) -> Reply {
    list(tail, uri, state, info, Projection::Live)
}

pub(super) fn monitor(uri: &Uri, state: &State, info: &Value) -> Reply {
    list("clients", uri, state, info, Projection::Monitor)
}

pub(super) fn detail(tail: &str, uri: &Uri, state: &State, info: &Value, admin: bool) -> Reply {
    if !matches!(view(tail), Some(View::Client(1..) | View::Mapping(1..) | View::Connection(1..))) {
        return failure(StatusCode::NOT_FOUND, "unknown detail resource");
    }
    list(tail, uri, state, info, Projection::Detail { admin })
}

#[derive(Clone, Copy)]
enum Projection {
    Live,
    Monitor,
    Detail { admin: bool },
}

// Explicit scalar names only. Never serialize nested registry records: they
// may also contain credentials, metadata or local IPC-only identifiers.
fn pick(row: &Value, keys: &[&str]) -> Value {
    let mut selected = serde_json::Map::new();
    for &key in keys {
        if let Some(value) = row.get(key).filter(|v| !v.is_array() && !v.is_object()) {
            selected.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(selected)
}

fn diagnostics(page: &crate::admin::web::Page, admin: bool) -> Value {
    let mut data = json!({});
    if let Some(client) = &page.client {
        let mut session = pick(client, &[
            "proxy_limit", "proxies_used", "ports_used", "port_limit", "udp_source_limit",
            "certificate_expires_unix", "ssh_signature", "pending_work_requests", "fulfilled_work_requests",
            "timed_out_work_requests", "cancelled_work_requests", "rejected_work_connections",
            "stale_work_connections",
        ]);
        for (name, keys) in [
            ("heartbeat", &["started","accepted","rejected","timeout_seconds","last_accepted_ms_ago","remaining_ms"][..]),
            ("keepalive", &["interval_seconds","timeout_seconds","sent","acknowledged","pending_ms","last_ack_ms_ago"]),
            ("registrations", &["accepted","rejected","withdrawn"]),
        ] {
            if client[name].is_object() { session[name] = pick(&client[name], keys); }
        }
        let last = &client["registrations"]["last_rejection"];
        if last.is_object() {
            session["registrations"]["last_rejection"] = pick(last, &["name","reason","occurred_unix"]);
        }
        data["session"] = session;
    }
    // A mapping's latest dial result may belong to another visitor. In a
    // connection detail never fall back to the parent mapping's report.
    if let Some(row) = page.connection.as_ref().or(page.mapping.as_ref()) {
        if admin && row["backend"].is_object() {
            data["backend"] = pick(&row["backend"], &["source","status","scope","address","error","received_unix"]);
        }
        let work = if page.connection.is_some() { &row["work_traffic"] } else { &row["closed_work_traffic"] };
        if work.is_object() {
            data["work"] = pick(work, &["work_id","scope","streams","compression","encryption",
                "sent_decoded","sent_encoded","received_decoded","received_encoded"]);
        }
        if row["xtcp_feedback"].is_object() {
            let feedback = &row["xtcp_feedback"];
            data["xtcp"] = pick(feedback, &["attempts","successes","failures"]);
            if feedback["last_report"].is_object() {
                data["xtcp"]["last"] = pick(&feedback["last_report"], &["success","protocol","mode","index","elapsed_ms"]);
            }
        }
    }
    data
}

fn list(tail: &str, uri: &Uri, state: &State, info: &Value, projection: Projection) -> Reply {
    let Some(view) = view(tail) else { return failure(StatusCode::NOT_FOUND, "unknown resource") };
    if view == View::Events {
        return failure(StatusCode::NOT_FOUND, "unknown resource");
    }
    let mut guard = Continuation::default();
    let Some(filters) = Filters::parse(uri, view, false, Some(&mut guard)) else {
        return failure(StatusCode::BAD_REQUEST, "invalid live query");
    };
    if !filters.allowed_in(info) {
        return failure(StatusCode::BAD_REQUEST, "filter unavailable in this mode");
    }
    if matches!(projection, Projection::Detail { .. }) && guard.instance.is_none() {
        return failure(StatusCode::BAD_REQUEST, "detail requires a gateway instance");
    }
    let monitor = matches!(projection, Projection::Monitor);
    let scope = match (projection, view) {
        (Projection::Monitor, _) => "monitor",
        (Projection::Detail { .. }, View::Connection(_)) => "console-connection",
        _ => tail,
    };
    let Ok(page) = state.live_page(view, &filters, info, scope, guard.cursor.as_deref()) else {
        return failure(StatusCode::CONFLICT, "stale cursor or changed filters");
    };
    if guard.instance.is_some_and(|id| page.status["instance_id"] != id) {
        return failure(StatusCode::CONFLICT, "gateway instance changed");
    }
    if page.missing { return failure(StatusCode::NOT_FOUND, "resource not found"); }
    let extra = match projection {
        Projection::Detail { admin } => Some(diagnostics(&page, admin)),
        _ => None,
    };
    let mut data = if page.list.is_null() {
        json!({"items":[], "next_cursor":null, "instance_id":page.status["instance_id"],
               "revision":page.status["revisions"]["connections"], "sampled_at_unix_ms":page.status["sampled_at_unix_ms"]})
    } else { page.list };
    data.as_object_mut().unwrap().retain(|key, _| matches!(key.as_str(),
        "items" | "next_cursor" | "instance_id" | "revision" | "sampled_at_unix_ms"));
    data["mode"] = info["mode"].clone();
    if let Some(detail) = extra { data["diagnostics"] = detail; }
    for row in data["items"].as_array_mut().expect("live resource list") {
        let extra = monitor.then(|| {
            let hb = &row["heartbeat"];
            json!({
                "heartbeat_age_ms": hb["last_pong_ms_ago"].as_u64().or_else(|| hb["last_accepted_ms_ago"].as_u64()),
                "heartbeat_remaining_ms": hb["remaining_ms"].as_u64(),
                "heartbeat_timeout": hb["timeout_seconds"].as_u64(),
                "registration_rejections": row["registration_rejections"].as_u64(),
                "waiting": row["pending_work_requests"].as_u64(),
                "timeouts": row["timed_out_work_requests"].as_u64(),
                "expires_unix": row["expires_unix"].as_i64()
            })
        });
        live_fields(row);
        if let Some(fields) = extra { row["monitor"] = fields; }
    }
    for (key, row) in [("client", page.client), ("mapping", page.mapping), ("connection", page.connection)] {
        let mut row = row.unwrap_or(Value::Null);
        live_fields(&mut row);
        data[key] = row;
    }
    reply(StatusCode::OK, data.to_string().into())
}

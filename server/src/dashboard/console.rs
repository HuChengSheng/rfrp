//! The dashboard samples only totals. Detailed rows use the live registry
//! and its guarded cursors, with the same role checks as other Web readers.
use super::*;
use crate::admin::web::{Filters, View};
use std::collections::VecDeque;
use std::sync::Mutex;

#[derive(Clone, Default)]
pub(super) struct Samples(Arc<Mutex<VecDeque<[u64; 4]>>>);

impl Samples {
    pub(super) fn push(&self, counts: [u64; 4]) {
        let mut rows = self.0.lock().unwrap();
        if rows.back().is_some_and(|p| p[0] > counts[0]) { rows.clear(); }
        if rows.len() >= 180 { rows.pop_front(); }
        rows.push_back(counts);
    }
}

fn asset(mime: &'static str, content: &'static [u8]) -> Reply {
    let mut res = reply(StatusCode::OK, Bytes::from_static(content));
    let headers = res.headers_mut();
    headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, header::HeaderValue::from_static("no-referrer"));
    headers.insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'"));
    res
}

// Only the embedded shell, immutable public resources and an HTML 404
// may be served before authentication. No data or settings are embedded.
pub(super) fn public(path: &str, html: bool) -> Option<Reply> {
    Some(match path {
        "/" | "/ui" | "/ui/" | "/console" | "/console/" =>
            asset("text/html; charset=utf-8", include_bytes!("assets/index.html")),
        "/console/app.css" => asset("text/css; charset=utf-8", include_bytes!("assets/app.css")),
        "/console/app.js" => asset("text/javascript; charset=utf-8", include_bytes!("assets/app.js")),
        "/console/vue-license.txt" => asset("text/plain; charset=utf-8", include_bytes!("assets/vue-license.txt")),
        _ if html && !path.starts_with("/api/") && !path.starts_with("/console/api/")
            && !path.starts_with("/ui/") && !path.starts_with("/static/")
            && !matches!(path, "/metrics" | "/api" | "/console/api" | "/favicon.ico") => {
            let mut page = asset("text/html; charset=utf-8", include_bytes!("assets/index.html"));
            *page.status_mut() = StatusCode::NOT_FOUND;
            page
        }
        _ => return None,
    })
}

pub(super) fn handle(uri: &hyper::Uri, state: &State, info: &Value, authenticated: bool,
                     viewer: bool, samples: &Samples) -> Reply {
    let live = info["mode"] != "frp" || authenticated;
    let admin = authenticated && !viewer;
    match uri.path() {
        "/console/api/live/clients" | "/console/api/live/mappings" | "/console/api/live/connections" if live =>
            resources::live(&uri.path()["/console/api/live/".len()..], uri, state, info),
        "/console/api/overview" if uri.query().is_none() => {
            let counts = state.console_status(info);
            let mut history = samples.0.lock().unwrap().clone();
            let now = counts["sampled_at_unix_ms"].as_u64().unwrap_or_default();
            if history.back().is_some_and(|row| row[0] >= now) { history.pop_back(); }
            history.push_back([now, counts["clients"].as_u64().unwrap_or_default(),
                counts["proxies"].as_u64().unwrap_or_default(), counts["connections"].as_u64().unwrap_or_default()]);
            let runtime = tokio::runtime::Handle::current().metrics();
            let total = |key:&str, encoded:&str| if info["mode"] == "frp" {
                counts["closed_work_traffic"][encoded].as_u64().unwrap_or_default()
            } else {
                counts["native_traffic"][key].as_u64().unwrap_or_default()
                    .saturating_add(counts["ssh_traffic"][key].as_u64().unwrap_or_default())
            };
            let result = json!({
                "version":env!("CARGO_PKG_VERSION"), "mode":counts["mode"], "live":live,
                "native_tls":(info["mode"] == "native").then(|| info["tls"].is_string()),
                "native_ssh":info["ssh"].is_object(),
                "certificate_periods":live.then(|| state.certificate_periods()),
                "instance_id":counts["instance_id"], "sampled_at_unix_ms":now,
                "uptime_seconds":counts["uptime_seconds"], "clients":counts["clients"],
                "mappings":counts["proxies"], "connections":counts["connections"], "by_type":counts["by_type"],
                "mapping_limit":counts["gateway_proxy_limit"], "ports":counts["port_usage"],
                "udp_sources":counts["udp"]["active_sources"], "udp_drops":counts["udp"]["dropped_packets"],
                "udp_expired":counts["udp"]["expired_sources"],
                "up":total("sent_plain","sent_encoded"),
                "down":total("received_plain","received_encoded"),
                "workers":runtime.num_workers(), "tasks": runtime.num_alive_tasks(),
                "queue":runtime.global_queue_depth(), "samples":history,
                "plugins":if admin && info["mode"] == "frp" { state.plugins.snapshot(None,None,0) } else { Value::Null }
            });
            reply(StatusCode::OK, result.to_string().into())
        }
        "/console/api/monitor" if live => resources::monitor(uri, state, info),
        "/console/api/traffic" if live => {
            let (mut port, mut after) = (None, None);
            for pair in uri.query().unwrap_or_default().split('&').filter(|p| !p.is_empty()) {
                let Some((key, value)) = pair.split_once('=') else {
                    return failure(StatusCode::BAD_REQUEST, "invalid port query");
                };
                let Some(value) = value.parse::<u16>().ok().filter(|p| *p > 0) else {
                    return failure(StatusCode::BAD_REQUEST, "invalid port");
                };
                match key {
                    "port" if port.is_none() => port = Some(value),
                    "after" if after.is_none() => after = Some(value),
                    _ => return failure(StatusCode::BAD_REQUEST, "invalid port query"),
                }
            }
            reply(StatusCode::OK, state.port_traffic(port, after.unwrap_or_default()).to_string().into())
        }
        path if path.starts_with("/console/api/detail/") => {
            if !live {
                return failure(StatusCode::FORBIDDEN, "management credentials required");
            }
            resources::detail(&path["/console/api/detail/".len()..], uri, state, info, admin)
        }
        "/console/api/events" if live => {
            let Some(filters) = Filters::from_form(uri, View::Events) else {
                return failure(StatusCode::BAD_REQUEST, "invalid event query");
            };
            if !filters.allowed_in(info) {
                return failure(StatusCode::BAD_REQUEST, "filter unavailable in this mode");
            }
            let page = state.web_page(View::Events, &filters, info);
            let mut result = page.list;
            result["instance_id"] = page.status["instance_id"].clone();
            reply(StatusCode::OK, result.to_string().into())
        }
        "/console/api/events" | "/console/api/monitor" | "/console/api/traffic" =>
            failure(StatusCode::FORBIDDEN, "management credentials required"),
        _ => failure(StatusCode::NOT_FOUND, "unknown console resource"),
    }
}

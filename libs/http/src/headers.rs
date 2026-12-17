use http::header::{self, HeaderMap, HeaderName, HeaderValue};

pub fn has_token(headers: &HeaderMap, name: HeaderName, token: &str) -> bool {
    headers.get_all(name).iter().filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',')).any(|value| value.trim().eq_ignore_ascii_case(token))
}

pub fn upgrade_protocol(headers: &HeaderMap) -> Option<HeaderValue> {
    if !has_token(headers, header::CONNECTION, "upgrade") { return None; }
    headers.get(header::UPGRADE).filter(|v| !v.as_bytes().is_empty() && v.to_str().is_ok()).cloned()
}

pub fn strip_hop(headers: &mut HeaderMap) {
    let names: Vec<_> = headers.get_all(header::CONNECTION).iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in names { headers.remove(name); }
    for name in ["connection", "keep-alive", "proxy-connection", "proxy-authenticate", "proxy-authorization",
                 "te", "trailer", "transfer-encoding", "upgrade"] {
        headers.remove(name);
    }
}

//! Only announced, end-to-end metadata can cross the HTTP/1 work stream.
use frp_wire::http_headers::strip_hop;
use hyper::{body::{Bytes, Frame}, header::{self, HeaderMap, HeaderName, HeaderValue}};
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Declared(HashSet<HeaderName>);

fn names(headers: &HeaderMap, key: HeaderName) -> impl Iterator<Item = HeaderName> + '_ {
    headers.get_all(key).iter().filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|s| HeaderName::from_bytes(s.trim().as_bytes()).ok())
}

impl Declared {
    pub(super) fn prepare(headers: &mut HeaderMap, overrides: &HeaderMap, enabled: bool) -> Self {
        let mut allowed = Self::default();
        let mut announcement = String::new();
        if enabled && headers.contains_key(header::TRAILER) {
            let hop: HashSet<_> = names(headers, header::CONNECTION).collect();
            for name in names(headers, header::TRAILER) {
                if hop.contains(&name) || overrides.contains_key(&name) || matches!(name.as_str(),
                    "connection" | "keep-alive" | "proxy-connection" | "te" | "trailer" | "upgrade"
                    | "transfer-encoding" | "content-length" | "content-encoding" | "content-type"
                    | "content-range" | "cache-control" | "max-forwards" | "host" | "authorization"
                    | "proxy-authorization" | "proxy-authenticate" | "www-authenticate" | "cookie"
                    | "set-cookie" | "forwarded" | "x-forwarded-for" | "x-forwarded-host"
                    | "x-forwarded-proto" | "x-real-ip" | "expect") {
                    continue;
                }
                if allowed.0.insert(name.clone()) {
                    if !announcement.is_empty() { announcement.push_str(", "); }
                    announcement.push_str(name.as_str());
                }
            }
        }
        strip_hop(headers);
        if !announcement.is_empty() {
            headers.remove(header::CONTENT_LENGTH);
            headers.insert(header::TRAILER, HeaderValue::from_str(&announcement).expect("valid header names"));
        }
        allowed
    }

    pub(super) fn filter(&self, frame: Frame<Bytes>) -> Frame<Bytes> {
        // HTTP/2 has no HTTP/1 chunk encoder to enforce the declaration.
        // Keep duplicate values and never promote trailers to normal headers.
        match frame.into_trailers() {
            Ok(mut fields) => {
                fields.retain(|name, _| self.0.contains(name));
                Frame::trailers(fields)
            }
            Err(data) => data,
        }
    }
}

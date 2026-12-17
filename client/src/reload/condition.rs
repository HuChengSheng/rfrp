//! Extension endpoints require a single, concrete version. Ordinary endpoints
//! retain the HTTP list and wildcard behavior used by existing editors.
use hyper::{header, HeaderMap, StatusCode};

pub(super) enum Target { File, Store }

pub(super) fn require(headers: &HeaderMap, target: Target) -> Result<(), (StatusCode, &'static str)> {
    let mut headers = headers.get_all(header::IF_MATCH).iter();
    let value = headers.next().ok_or((StatusCode::PRECONDITION_REQUIRED, "If-Match is required"))?;
    let (prefix, digits, message) = match target {
        Target::File => ("", 64, "expected one strong configuration tag"),
        Target::Store => ("rfrp-store-", 32, "expected one strong Store tag"),
    };
    let valid = value.to_str().ok()
        .and_then(|tag| tag.strip_prefix('"')?.strip_suffix('"')?.strip_prefix(prefix))
        .is_some_and(|s| s.len() == digits && s.bytes().all(|b| b.is_ascii_hexdigit()));
    if !valid || headers.next().is_some() {
        return Err((StatusCode::PRECONDITION_FAILED, message));
    }
    Ok(())
}

pub(super) fn matches(headers: &HeaderMap, current: Option<&str>) -> bool {
    if !headers.contains_key(header::IF_MATCH) { return true; }
    let Some(current) = current else { return false };
    headers.get_all(header::IF_MATCH).iter().filter_map(|value| value.to_str().ok())
        .flat_map(|v| v.split(',')).map(str::trim).any(|v| v == "*" || v == current)
}

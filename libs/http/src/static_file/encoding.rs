use super::{gzip, response, Body};
use http::{header, HeaderMap, HeaderValue, Response, StatusCode};
use hyper::body::Bytes;

// HTTP quality values are thousandths. Invalid weights must not enable gzip.
fn quality(param: &str) -> Option<u16> {
    let (name, value) = param.trim().split_once('=')?;
    if !name.trim().eq_ignore_ascii_case("q") {
        return None;
    }
    let value = value.trim();
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match whole {
        "1" if fraction.bytes().all(|b| b == b'0') => Some(1000),
        "0" => Some(fraction.bytes().zip([100, 10, 1])
            .map(|(b, scale)| u16::from(b - b'0') * scale).sum()),
        _ => None,
    }
}

#[derive(Default)]
struct Preferences {
    gzip: Option<u16>,
    identity: Option<u16>,
    wildcard: Option<u16>,
}

impl Preferences {
    fn parse(headers: &HeaderMap) -> Self {
        let mut prefs = Self::default();
        for field in headers.get_all(header::ACCEPT_ENCODING) {
            let Ok(value) = field.to_str() else { continue };
            for item in value.split(',') {
                let (coding, param) = item.split_once(';').map_or((item, None), |(k, v)| (k, Some(v)));
                let coding = coding.trim();
                let slot = if coding.eq_ignore_ascii_case("gzip") {
                    &mut prefs.gzip
                } else if coding.eq_ignore_ascii_case("identity") {
                    &mut prefs.identity
                } else if coding == "*" {
                    &mut prefs.wildcard
                } else {
                    continue;
                };
                // Keep exclusions even if another field repeats the coding.
                let weight = param.map_or(1000, |p| quality(p).unwrap_or(0));
                *slot = Some(slot.unwrap_or(weight).min(weight));
            }
        }
        prefs
    }
}

pub(super) fn select(headers: &HeaderMap, mut res: Response<Body>, gzip_available: bool) -> Response<Body> {
    match res.status() {
        StatusCode::OK | StatusCode::PARTIAL_CONTENT => {
            let prefs = Preferences::parse(headers);
            let weight = prefs.gzip.or(prefs.wildcard).unwrap_or(0);
            let identity_forbidden = prefs.identity.or(prefs.wildcard) == Some(0);
            if gzip_available && weight > 0 && weight >= prefs.identity.unwrap_or(0) {
                res = gzip(res);
            } else if identity_forbidden {
                res = response(StatusCode::NOT_ACCEPTABLE, Bytes::new());
            }
        }
        // A cache revalidating a stored response still needs its variant key.
        StatusCode::NOT_MODIFIED => {}
        _ => return res,
    }
    res.headers_mut().append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    res
}

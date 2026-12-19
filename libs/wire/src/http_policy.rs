//! Canonical HTTP registration policy shared by the local configuration
//! check and the gateway after any registration plugin has run.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use http::header::{HeaderMap, HeaderName, HeaderValue};
use rfrp_proxy::Credentials as ExpectedCredentials;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Registration {
    http_user: String,
    http_pwd: String,
    route_by_http_user: String,
    host_header_rewrite: String,
    headers: Option<BTreeMap<String, String>>,
    response_headers: Option<BTreeMap<String, String>>,
}

#[derive(Default)]
pub struct Policy {
    pub route_user: String,
    expected: Option<ExpectedCredentials>,
    pub host: Option<HeaderValue>,
    pub request_headers: HeaderMap,
    pub response_headers: HeaderMap,
}

pub struct Credentials(Vec<u8>, usize);

impl Credentials {
    pub fn parse(value: Option<&HeaderValue>) -> Option<Self> {
        let (scheme, data) = value?.to_str().ok()?.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        let decoded = STANDARD.decode(data).ok()?;
        let colon = decoded.iter().position(|&b| b == b':')?;
        Some(Self(decoded, colon))
    }
    pub fn user(&self) -> Option<&str> {
        std::str::from_utf8(&self.0[..self.1]).ok()
    }
}

fn headers(input: Option<BTreeMap<String, String>>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in input.into_iter().flatten() {
        let name =
            HeaderName::from_bytes(name.as_bytes()).context("invalid configured header name")?;
        ensure!(!matches!(name.as_str(), "connection" | "content-length" | "transfer-encoding" |
            "host" | "keep-alive" | "proxy-connection" | "upgrade" | "trailer" | "te"),
            "configured header {name} is reserved for HTTP transport; use hostHeaderRewrite for Host");
        let value =
            HeaderValue::from_bytes(value.as_bytes()).context("invalid configured header value")?;
        ensure!(
            headers.insert(name, value).is_none(),
            "duplicate configured header name"
        );
    }
    Ok(headers)
}

impl Policy {
    pub fn public_summary(&self) -> Value {
        serde_json::json!({"basic_auth_required":self.expected.is_some(),
            "route_by_http_user":self.route_user,"host_header_rewrite":self.host.as_ref().and_then(|h|h.to_str().ok())})
    }
    pub fn parse(req: &Value, kind: &str) -> Result<Self> {
        let r = Registration::deserialize(req)
            .map_err(|_| anyhow::anyhow!("invalid HTTP policy fields"))?;
        let expected = ExpectedCredentials::configured(&r.http_user, &r.http_pwd);
        let host = if r.host_header_rewrite.is_empty() {
            None
        } else {
            let authority = r
                .host_header_rewrite
                .parse::<http::uri::Authority>()
                .context("invalid hostHeaderRewrite")?;
            ensure!(
                !authority.as_str().contains('@'),
                "invalid hostHeaderRewrite"
            );
            Some(HeaderValue::from_str(authority.as_str())?)
        };
        let policy = Self {
            route_user: r.route_by_http_user,
            expected,
            host,
            request_headers: headers(r.headers)?,
            response_headers: headers(r.response_headers)?,
        };
        ensure!(matches!(kind, "http" | "tcpmux")
            || (policy.route_user.is_empty() && policy.expected.is_none()),
            "HTTP authentication and user routing require an HTTP or TCPMUX proxy");
        ensure!(kind == "http" || (policy.host.is_none()
            && policy.request_headers.is_empty() && policy.response_headers.is_empty()),
            "HTTP header rewriting requires an HTTP proxy");
        Ok(policy)
    }
    // Route policy belongs to the entire group. Ignore ordering and header
    // name case, but never silently inherit different credentials or values.
    pub fn same_group_policy(&self, other: &Self) -> bool {
        self.route_user == other.route_user
            && self.expected == other.expected
            && self.host == other.host
            && self.request_headers == other.request_headers
            && self.response_headers == other.response_headers
    }

    pub fn permits(&self, credentials: Option<&Credentials>) -> bool {
        let Some(expected) = &self.expected else {
            return true;
        };
        credentials.is_some_and(|c| expected.matches(&c.0[..c.1], &c.0[c.1 + 1..]))
    }
}

pub fn apply(headers: &mut HeaderMap, settings: &HeaderMap) {
    for (key, value) in settings {
        headers.insert(key, value.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_credentials_match_independent_registrations_and_basic_auth() {
        let policy = |user: &str, password: &str| {
            Policy::parse(&serde_json::json!({"http_user": user, "http_pwd": password}), "http").unwrap()
        };
        let open = policy("", "");
        assert!(open.permits(None));
        assert!(open.same_group_policy(&Policy::default()));
        for (user, password) in [("", "abc"), ("abc", ""), ("a", "bc"), ("ab", "c:d")] {
            let auth = policy(user, password);
            assert!(auth.same_group_policy(&policy(user, password)));
            assert!(!auth.same_group_policy(&open));
            assert!(!auth.same_group_policy(&policy(user, "other")));
            assert!(!auth.permits(None));
            let value = STANDARD.encode(format!("{user}:{password}"));
            let header = HeaderValue::from_str(&format!("Basic {value}")).unwrap();
            let actual = Credentials::parse(Some(&header)).unwrap();
            assert!(auth.permits(Some(&actual)));
            assert!(!policy("other", password).permits(Some(&actual)));
        }
        assert!(!policy("a", "bc").same_group_policy(&policy("ab", "c")));
    }
}

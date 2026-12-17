//! Browser credentials are scoped to this listener's read-only console.
use super::{failure, reply, Access, Incoming, Method, Reply, Request, Role, StatusCode};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use http_body_util::{BodyExt, Limited};
use hyper::{header, HeaderMap};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
use zeroize::Zeroize;

pub(super) const SESSION: &str = "/console/api/session";
const LOGIN: &str = "/console/api/login";
const LOGOUT: &str = "/console/api/logout";
const MAX_SESSIONS: usize = 256;
const MAX_SOURCES: usize = 1024;
const WINDOW: Duration = Duration::from_secs(60);
const ATTEMPTS: usize = 8;

pub(super) fn is_endpoint(path: &str) -> bool {
    matches!(path, SESSION | LOGIN | LOGOUT)
}

pub(super) fn accepts_html(req: &Request<Incoming>) -> bool {
    req.headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|mime| mime.split(';').next().unwrap_or("").trim() == "text/html")
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    username: String,
    password: String,
}

impl Drop for Login {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

#[derive(Clone)]
struct Session {
    username: String,
    role: Role,
    deadline: Instant,
}

#[derive(Default)]
struct Store {
    sessions: HashMap<[u8; 32], Session>,
    attempts: HashMap<IpAddr, (Instant, usize)>,
}

impl Store {
    // Count before awaiting verification to bound simultaneous attempts too.
    fn admit(&mut self, ip: IpAddr, now: Instant) -> bool {
        self.attempts
            .retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        if self.attempts.len() >= MAX_SOURCES && !self.attempts.contains_key(&ip) {
            return false;
        }
        let (_, count) = self.attempts.entry(ip).or_insert((now, 0));
        if *count >= ATTEMPTS {
            return false;
        }
        *count += 1;
        true
    }

    fn session(&mut self, digest: &[u8; 32], now: Instant) -> Option<Session> {
        let session = self.sessions.get(digest)?;
        if session.deadline > now {
            return Some(session.clone());
        }
        self.sessions.remove(digest);
        None
    }

    fn insert(
        &mut self,
        previous: Option<[u8; 32]>,
        digest: [u8; 32],
        session: Session,
        now: Instant,
    ) {
        self.sessions.retain(|_, s| s.deadline > now);
        if let Some(old) = previous {
            self.sessions.remove(&old);
        }
        if self.sessions.len() >= MAX_SESSIONS {
            if let Some(oldest) = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.deadline)
                .map(|(k, _)| *k)
            {
                self.sessions.remove(&oldest);
            }
        }
        self.sessions.insert(digest, session);
    }
}

pub(super) struct Console {
    access: Access,
    name: String,
    ttl: Duration,
    secure: bool,
    store: Mutex<Store>,
}

fn limited() -> Reply {
    let mut r = failure(StatusCode::TOO_MANY_REQUESTS, "try again later");
    r.headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("60"));
    r
}

fn origin_ok(headers: &HeaderMap, secure: bool) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(host) = hosts.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(origin) = origins.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    hosts.next().is_none()
        && origins.next().is_none()
        && headers.get("x-rfrp-console").is_some_and(|v| v == "1")
        && headers
            .get("sec-fetch-site")
            .is_none_or(|v| v == "same-origin")
        && host.parse::<hyper::http::uri::Authority>().is_ok()
        && origin.eq_ignore_ascii_case(&format!(
            "{}://{host}",
            if secure { "https" } else { "http" }
        ))
}

impl Console {
    pub(super) fn new(
        access: Access,
        minutes: Option<u32>,
        port: u16,
        secure: bool,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            access,
            name: format!(
                "{}rfrp_console_{port}",
                if secure { "__Secure-" } else { "" }
            ),
            ttl: rfrp_native::web_auth::session_lifetime(minutes)?,
            secure,
            store: Mutex::default(),
        })
    }

    fn cookie(&self, headers: &HeaderMap) -> Option<[u8; 32]> {
        let mut found = None;
        for field in headers.get_all(header::COOKIE) {
            for item in field.to_str().ok()?.split(';') {
                if let Some((key, value)) = item.trim().split_once('=') {
                    if key != self.name {
                        continue;
                    }
                    if found.is_some() || value.len() != 43 {
                        return None;
                    }
                    found = Some(Sha256::digest(value.as_bytes()).into());
                }
            }
        }
        found
    }

    fn set_cookie(&self, response: &mut Reply, value: &str) {
        // No Expires / Max-Age for a live session. The absolute server-side
        // deadline is independent of browser session restoration and polling.
        let mut text = format!(
            "{}={value}; Path=/console/api/; HttpOnly; SameSite=Strict",
            self.name
        );
        if self.secure {
            text.push_str("; Secure");
        }
        if value.is_empty() {
            text.push_str("; Max-Age=0");
        }
        let mut cookie = header::HeaderValue::from_str(&text).expect("base64url cookie");
        cookie.set_sensitive(true);
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }

    fn describe(session: &Session) -> Reply {
        let role = if session.role == Role::Viewer {
            "viewer"
        } else {
            "admin"
        };
        reply(
            StatusCode::OK,
            json!({"mode":"session", "username":session.username,"role":role,
            "remainingMs": session.deadline.saturating_duration_since(Instant::now()).as_millis()})
            .to_string()
            .into(),
        )
    }

    fn lookup(&self, headers: &HeaderMap) -> Option<Session> {
        let digest = self.cookie(headers)?;
        self.store.lock().unwrap().session(&digest, Instant::now())
    }

    async fn basic(&self, headers: &HeaderMap) -> Option<Role> {
        match &self.access {
            Access::Basic(auth) => auth.authenticate(headers),
            Access::Hash(auth) => auth.check(headers).await,
        }
    }

    pub(super) async fn authorize(&self, req: &Request<Incoming>) -> Option<Role> {
        if req.method() == Method::GET && req.uri().path().starts_with("/console/api/") {
            if let Some(session) = self.lookup(req.headers()) {
                return Some(session.role);
            }
            // The console never silently falls back to cached browser Basic credentials.
            if req.headers().contains_key("x-rfrp-console") {
                return None;
            }
        }
        let role = self.basic(req.headers()).await;
        if role.is_none() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        role
    }

    pub(super) async fn handle(&self, req: Request<Incoming>, peer: IpAddr) -> Reply {
        let path = req.uri().path();
        if req.uri().query().is_some() {
            return failure(StatusCode::BAD_REQUEST, "unexpected query");
        }
        if path == SESSION {
            if req.method() != Method::GET {
                return failure(StatusCode::METHOD_NOT_ALLOWED, "GET required");
            }
            if let Some(session) = self.lookup(req.headers()) {
                return Self::describe(&session);
            }
            return reply(StatusCode::OK, json!({"mode":"login"}).to_string().into());
        }
        if req.method() != Method::POST {
            return failure(StatusCode::METHOD_NOT_ALLOWED, "POST required");
        }
        if !origin_ok(req.headers(), self.secure) {
            return failure(StatusCode::FORBIDDEN, "same origin required");
        }
        let previous = self.cookie(req.headers());
        if path == LOGOUT {
            if let Some(id) = previous {
                self.store.lock().unwrap().sessions.remove(&id);
            }
            let mut response = reply(StatusCode::NO_CONTENT, Default::default());
            self.set_cookie(&mut response, "");
            return response;
        }
        if !req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
        {
            return failure(StatusCode::UNSUPPORTED_MEDIA_TYPE, "JSON required");
        }
        let Ok(body) = Limited::new(req.into_body(), 8192).collect().await else {
            return failure(StatusCode::PAYLOAD_TOO_LARGE, "invalid login body");
        };
        let Ok(login) = serde_json::from_slice::<Login>(&body.to_bytes()) else {
            return failure(StatusCode::BAD_REQUEST, "invalid login body");
        };
        if !self.store.lock().unwrap().admit(peer, Instant::now()) {
            return limited();
        }
        let role = match &self.access {
            Access::Basic(accounts) => {
                accounts.verify(login.username.as_bytes(), login.password.as_bytes())
            }
            Access::Hash(admin) => admin.verify(&login.username, &login.password).await,
        };
        let Some(role) = role else {
            tokio::time::sleep(Duration::from_millis(250)).await;
            return failure(StatusCode::UNAUTHORIZED, "invalid credentials");
        };
        let mut bytes = [0u8; 32];
        if OsRng.try_fill_bytes(&mut bytes).is_err() {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "session unavailable");
        }
        let key = URL_SAFE_NO_PAD.encode(bytes);
        let now = Instant::now();
        let session = Session {
            username: login.username.clone(),
            role,
            deadline: now + self.ttl,
        };
        let mut response = Self::describe(&session);
        self.set_cookie(&mut response, &key);
        let mut store = self.store.lock().unwrap();
        store.attempts.remove(&peer);
        store.insert(
            previous,
            Sha256::digest(key.as_bytes()).into(),
            session,
            now,
        );
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absolute_expiry_rotation_and_capacity() {
        let mut store = Store::default();
        let now = Instant::now();
        let session = Session {
            username: "admin".into(),
            role: Role::Administrator,
            deadline: now + WINDOW,
        };
        store.insert(None, [1; 32], session.clone(), now);
        store.insert(Some([1; 32]), [2; 32], session.clone(), now);
        assert!(store.session(&[1; 32], now).is_none());
        assert!(store
            .session(&[2; 32], now + Duration::from_secs(59))
            .is_some());
        assert!(store.session(&[2; 32], now + WINDOW).is_none());
        for i in 0..=MAX_SESSIONS {
            store.insert(
                None,
                Sha256::digest(i.to_le_bytes()).into(),
                session.clone(),
                now,
            );
        }
        assert_eq!(store.sessions.len(), MAX_SESSIONS);
    }

    #[test]
    fn bounded_attempts_recover_after_window() {
        let now = Instant::now();
        let ip = IpAddr::from([127, 0, 0, 1]);
        let mut store = Store::default();
        for _ in 0..ATTEMPTS {
            assert!(store.admit(ip, now));
        }
        assert!(!store.admit(ip, now));
        assert!(store.admit(ip, now + WINDOW));
    }
}

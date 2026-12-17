//! Session-owned backend probes. Only transitions reach the control writer.
use anyhow::{ensure, Context, Result};
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, HOST, LOCATION, REFERER},
    Client, Url,
};
use serde::Deserialize;
use std::{net::Ipv6Addr, sync::{Arc, Mutex}, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout, timeout_at, Instant},
};

#[derive(Default, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    #[serde(rename = "type")]
    kind: String,
    timeout_seconds: i64,
    interval_seconds: i64,
    max_failed: i64,
    path: String,
    http_headers: Vec<Header>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: String,
    value: String,
}

#[derive(Clone, PartialEq)]
enum Target {
    Tcp(String, u16),
    Http(Url, HeaderMap),
}

#[derive(Clone, PartialEq)]
pub struct Probe {
    target: Target,
    timeout: Duration,
    interval: Duration,
    threshold: u64,
}

#[derive(Clone, Copy)]
struct Outcome {
    result: &'static str,
    http_status: Option<u16>,
    redirects: Option<u8>,
    cross_origin: bool,
}

impl Outcome {
    fn simple(result: &'static str) -> Self {
        Self { result, http_status: None, redirects: None, cross_origin: false }
    }
}

#[derive(Default, Clone, Copy)]
struct Health {
    checks: u64,
    failures: u64,
    healthy: bool,
    last: Option<(Outcome, Instant, Duration)>,
    in_flight: bool,
}

impl Health {
    fn complete(&mut self, outcome: Outcome, started: Instant, threshold: u64) -> bool {
        let previous = self.healthy;
        let now = Instant::now();
        self.last = Some((outcome, now, now.saturating_duration_since(started)));
        self.in_flight = false;
        self.checks = self.checks.saturating_add(1);
        if outcome.result == "ok" {
            self.failures = 0;
            self.healthy = true;
        } else {
            self.failures = self.failures.saturating_add(1);
            self.healthy &= self.failures < threshold;
        }
        previous != self.healthy
    }
}

// A separate object per monitor generation. A cancelled worker can never
// publish into the replacement proxy, even if both have the same name.
pub(crate) struct Observation {
    kind: &'static str,
    threshold: u64,
    interval: Duration,
    timeout: Duration,
    state: Mutex<Health>,
}

impl Observation {
    pub(crate) fn snapshot(&self) -> serde_json::Value {
        let current = *self.state.lock().unwrap();
        let state = match (current.last, current.healthy, current.failures) {
            (None, _, _) => "pending",
            (_, false, _) => "unhealthy",
            (_, true, 0) => "healthy",
            _ => "degraded",
        };
        // Only fixed labels and counters leave the monitor. Request headers,
        // URLs, response bodies and raw error strings can contain credentials.
        serde_json::json!({
            "type": self.kind, "state": state, "checks": current.checks,
            "consecutive_failures": current.failures, "max_failed": self.threshold,
            "interval_seconds": self.interval.as_secs(), "timeout_seconds": self.timeout.as_secs(),
            "in_flight": current.in_flight,
            "last_result": current.last.map(|(result,_,_)| result.result),
            "http_status": current.last.and_then(|(result,_,_)| result.http_status),
            "redirects": current.last.and_then(|(result,_,_)| result.redirects),
            "cross_origin": current.last.and_then(|(result,_,_)| result.redirects.map(|_| result.cross_origin)),
            "last_duration_ms": current.last.map(|(_,_,duration)| duration.as_millis()),
            "last_check_ms_ago": current.last.map(|(_,end,_)| end.elapsed().as_millis()),
        })
    }

    #[cfg(feature = "standalone")]
    pub(crate) fn failed(&self) -> bool {
        self.state.lock().unwrap().failures != 0
    }
}

impl Settings {
    pub fn prepare(&self, host: &str, port: u16) -> Result<Option<Probe>> {
        let target = match self.kind.as_str() {
            "" => return Ok(None),
            "tcp" if port == 0 => return Ok(None),
            "tcp" => Target::Tcp(host.to_owned(), port),
            "http" => {
                ensure!(!self.path.is_empty(), "HTTP health check path is required");
                if port == 0 {
                    return Ok(None);
                }
                let host = if host.parse::<Ipv6Addr>().is_ok() {
                    format!("[{host}]")
                } else {
                    host.to_owned()
                };
                ensure!(
                    !host.contains(['/', '?', '#', '@', '\\']),
                    "invalid HTTP probe backend"
                );
                let slash = if self.path.starts_with('/') { "" } else { "/" };
                let url = Url::parse(&format!("http://{host}:{port}{slash}{}", self.path))
                    .context("invalid HTTP probe URL")?;
                let mut headers = HeaderMap::new();
                for header in &self.http_headers {
                    let name = HeaderName::from_bytes(header.name.as_bytes())
                        .context("invalid health check header name")?;
                    let value = HeaderValue::from_str(&header.value)
                        .context("invalid health check header value")?;
                    if name == HOST && value.is_empty() {
                        headers.remove(HOST);
                    } else {
                        headers.insert(name, value);
                    }
                }
                Target::Http(url, headers)
            }
            _ => anyhow::bail!("health check type must be tcp or http"),
        };
        let seconds = |n, default| Duration::from_secs(if n > 0 { n as u64 } else { default });
        Ok(Some(Probe {
            target,
            timeout: seconds(self.timeout_seconds, 3),
            interval: seconds(self.interval_seconds, 10),
            threshold: self.max_failed.max(1) as u64,
        }))
    }
}

impl Probe {
    pub fn needs_http(&self) -> bool {
        matches!(self.target, Target::Http(..))
    }

    pub(crate) fn observation(&self) -> Arc<Observation> {
        Arc::new(Observation {
            kind: if self.needs_http() { "http" } else { "tcp" },
            threshold: self.threshold, interval: self.interval, timeout: self.timeout,
            state: Mutex::default(),
        })
    }

    async fn check_http(&self, client: &Client, mut url: Url, mut headers: HeaderMap) -> Outcome {
        // Go's default client stops before starting request eleven. All
        // hops, including response reads, share the original probe deadline.
        const MAX_REDIRECTS: u8 = 9;
        let Some(deadline) = Instant::now().checked_add(self.timeout) else {
            return Outcome::simple("request_error");
        };
        let mut outcome = Outcome { redirects: Some(0), ..Outcome::simple("redirect_error") };
        let explicit_referer = headers.contains_key(REFERER);
        for followed in 0..=MAX_REDIRECTS {
            if Instant::now() >= deadline {
                outcome.result = "timeout";
                return outcome;
            }
            outcome.redirects = Some(followed);
            let request = client.get(url.clone()).headers(headers.clone());
            let mut response = match timeout_at(deadline, request.send()).await {
                Ok(Ok(response)) => response,
                Ok(Err(err)) => {
                    outcome.result = if err.is_timeout() { "timeout" }
                        else if err.is_connect() { "connect_error" }
                        else { "request_error" };
                    return outcome;
                }
                Err(_) => {
                    outcome.result = "timeout";
                    return outcome;
                }
            };
            let status = response.status();
            let location = response.headers().get(LOCATION).filter(|h|
                !h.is_empty() && matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308));
            if let Some(location) = location {
                if followed == MAX_REDIRECTS { return outcome; }
                let Ok(raw) = location.to_str() else { return outcome };
                let Ok(mut next) = url.join(raw) else { return outcome };
                if !matches!(next.scheme(), "http" | "https") || next.host().is_none()
                    || !next.username().is_empty() || next.password().is_some() {
                    return outcome;
                }
                next.set_fragment(None);
                if url.origin() != next.origin() {
                    // Probe-specific credentials can have arbitrary names.
                    // Never restore them on a later return to the first origin.
                    headers.clear();
                    outcome.cross_origin = true;
                } else {
                    // Only a relative redirect inherits a custom virtual host.
                    if Url::parse(raw).is_ok() || raw.trim_start().starts_with("//") {
                        headers.remove(HOST);
                    }
                    url.set_fragment(None);
                    if !outcome.cross_origin && !explicit_referer {
                        if let Ok(value) = HeaderValue::from_str(url.as_str()) {
                            headers.insert(REFERER, value);
                        }
                    }
                }
                url = next;
                continue;
            }
            // A final response header decides the result. Drain the body
            // for reuse only within the time left on the original deadline.
            while Instant::now() < deadline {
                if !matches!(timeout_at(deadline, response.chunk()).await, Ok(Ok(Some(_)))) { break; }
            }
            outcome.http_status = Some(status.as_u16());
            outcome.result = if status.is_success() { "ok" } else { "http_status" };
            return outcome;
        }
        outcome
    }

    async fn check(&self, resolver: &crate::dns::Resolver, http: Option<&Client>) -> Outcome {
        match &self.target {
            Target::Tcp(host, port) => Outcome::simple(
                match timeout(self.timeout, resolver.connect(host, *port)).await {
                    Ok(Ok(_)) => "ok",
                    Ok(Err(err)) if err.kind() == std::io::ErrorKind::TimedOut => "timeout",
                    Ok(Err(_)) => "connect_error",
                    Err(_) => "timeout",
                }
            ),
            Target::Http(url, headers) => {
                let client = http.expect("HTTP probes require the session HTTP client");
                self.check_http(client, url.clone(), headers.clone()).await
            }
        }
    }

    pub async fn run(
        self,
        name: String,
        generation: u64,
        resolver: crate::dns::Resolver,
        http: Option<Client>,
        observation: Option<Arc<Observation>>,
        events: mpsc::Sender<(String, u64, bool)>,
    ) {
        let mut state = Health::default();
        loop {
            if let Some(obs) = &observation {
                obs.state.lock().unwrap().in_flight = true;
            }
            let started = Instant::now();
            let outcome = self.check(&resolver, http.as_ref()).await;
            let changed = state.complete(outcome, started, self.threshold);
            if let Some(obs) = &observation {
                *obs.state.lock().unwrap() = state;
            }
            if changed && events.send((name.clone(), generation, state.healthy)).await.is_err() {
                return;
            }
            sleep(self.interval).await;
        }
    }
}

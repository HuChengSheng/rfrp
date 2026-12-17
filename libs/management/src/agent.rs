use crate::{Client, Error, Result};
pub use rfrp_client_state::{DrainOutcome, WorkCredentials};
use hyper::{header::HeaderValue, Method};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

pub type Status = BTreeMap<String, Vec<ProxyStatus>>;

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSave { None, Saved, Stale, MissingVersion, Locked, Draining, Failed }

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigReload { None, Accepted, Rejected }

/// Process-local API outcomes. No configuration text or credentials.
#[derive(Debug, Deserialize, Serialize)]
pub struct ConfigStatus {
    pub save: ConfigSave,
    pub save_http_status: Option<u16>,
    pub save_attempts: u64,
    pub reload: ConfigReload,
    pub reload_attempts: u64,
    pub reload_revision: Option<u64>,
    pub pending_reload: bool,
    pub desired_revision: u64,
    pub applied_revision: u64,
}

/// All counters in this sample refer to a single active control session.
#[derive(Deserialize, Serialize)]
pub struct Heartbeat {
    pub interval_seconds: Option<u64>,
    pub timeout_seconds: Option<u64>,
    pub sent: u64,
    pub received: u64,
    pub auth_failures: u64,
    pub last_control_ms_ago: Option<u64>,
    pub last_pong_ms_ago: Option<u64>,
    pub remaining_ms: Option<u64>,
}

#[derive(Deserialize, Serialize)]
pub struct ClientHeartbeat {
    pub connected: bool,
    pub transport_protocol: Option<String>,
    pub wire_protocol: Option<String>,
    pub heartbeat: Option<Heartbeat>,
}

/// Read-only rfrpc control lifecycle. Counts are local to this instance.
#[derive(Deserialize, Serialize)]
pub struct ControlSession {
    pub mode: String,
    pub phase: String,
    pub connected: bool,
    pub transport_protocol: Option<String>,
    pub wire_protocol: Option<String>,
    pub login_fail_exit: bool,
    pub attempts: u64,
    pub successful_logins: u64,
    pub reconnects: u64,
    pub failed_attempts: u64,
    pub consecutive_failures: u64,
    pub last_failure: Option<String>,
    pub retry_in_ms: Option<u64>,
    pub online_seconds: Option<u64>,
    pub applied_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_dns: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_credentials: Option<WorkCredentials>,
}

#[derive(Deserialize, Serialize)]
pub struct ProxyStatus {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub err: String,
    pub local_addr: String,
    pub plugin: String,
    pub remote_addr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Preserve fields such as rfrpc's visitor certificate and backend TLS status.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Latest completed backend probe. The registration phase is independent
/// from this observation, for example when a gateway denies a healthy proxy.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HealthCheck {
    #[serde(rename = "type")]
    pub kind: String,
    pub state: String,
    pub checks: u64,
    pub consecutive_failures: u64,
    pub max_failed: u64,
    pub interval_seconds: u64,
    pub timeout_seconds: u64,
    pub in_flight: bool,
    pub last_result: Option<String>,
    pub http_status: Option<u16>,
    /// Redirects followed by the last completed HTTP probe, up to nine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirects: Option<u8>,
    /// True when the probe crossed a scheme, host or port boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_origin: Option<bool>,
    pub last_duration_ms: Option<u64>,
    pub last_check_ms_ago: Option<u64>,
}

/// Completed tls2raw visitor handshakes and local TCP dials. Timeouts are
/// counted separately from failures at both stages.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Tls2RawStats {
    pub handshake_ok: u64,
    pub handshake_failed: u64,
    pub handshake_timeout: u64,
    pub dial_ok: u64,
    pub dial_failed: u64,
    pub dial_timeout: u64,
}

impl ProxyStatus {
    pub fn tls2raw_stats(&self) -> Result<Option<Tls2RawStats>> {
        self.extra.get("tls2raw").map(|value| {
            serde_json::from_value(value.clone()).map_err(|_| Error::InvalidResponse)
        }).transpose()
    }

    /// Official frpc, earlier rfrpc and unmonitored routes have no health field.
    pub fn health_check(&self) -> Result<Option<HealthCheck>> {
        self.extra.get("health").map(|value| {
            serde_json::from_value(value.clone()).map_err(|_| Error::InvalidResponse)
        }).transpose()
    }
}

/// Configuration can contain credentials. No Debug or Serialize implementation.
pub struct ConfigSnapshot {
    pub content: String,
    version: Option<HeaderValue>,
    endpoint: Arc<()>,
}

impl ConfigSnapshot {
    pub fn versioned(&self) -> bool {
        self.version.is_some()
    }
}

impl Client {
    /// Requires the rfrpc extension. Official frpc returns HTTP 404.
    pub async fn control_session(&self) -> Result<ControlSession> {
        let session: ControlSession = serde_json::from_slice(&self.get("/api/session").await?.data)
            .map_err(|_| Error::InvalidResponse)?;
        if session.mode != "frp" || session.connected != (session.phase == "online")
            || session.connected != session.online_seconds.is_some()
            || (session.phase == "backoff") != session.retry_in_ms.is_some()
            || session.reconnects != session.successful_logins.saturating_sub(1) {
            return Err(Error::InvalidResponse);
        }
        Ok(session)
    }

    pub async fn get_all_proxy_status(&self) -> Result<Status> {
        let reply = self.get("/api/status").await?;
        serde_json::from_slice(&reply.data).map_err(|_| Error::InvalidResponse)
    }

    /// rfrpc filters before serialization. Official frpc and earlier rfrpc
    /// return all groups, so apply both predicates again on the caller side.
    pub async fn filtered_proxy_status(&self, name: Option<&str>, kind: Option<&str>) -> Result<Status> {
        if name == Some("") || kind.is_some_and(|k| !matches!(k,
            "tcp" | "udp" | "http" | "https" | "stcp" | "sudp" | "xtcp" | "tcpmux")) {
            return Err(Error::InvalidArgument);
        }
        if name.is_none() && kind.is_none() { return self.get_all_proxy_status().await; }
        let mut fields = Vec::new();
        if let Some(n) = name { fields.push(format!("name={}", utf8_percent_encode(n, NON_ALPHANUMERIC))); }
        if let Some(k) = kind { fields.push(format!("type={k}")); }
        let reply = self.get(&format!("/api/status?{}", fields.join("&"))).await?;
        let mut groups: Status = serde_json::from_slice(&reply.data).map_err(|_| Error::InvalidResponse)?;
        groups.retain(|key, rows| {
            rows.retain(|row| name.is_none_or(|v| v == row.name)
                && kind.is_none_or(|v| v == key && v == row.kind));
            !rows.is_empty()
        });
        if name.is_some() && groups.values().map(Vec::len).sum::<usize>() > 1 {
            return Err(Error::InvalidResponse);
        }
        Ok(groups)
    }

    pub async fn get_proxy_status(&self, name: &str) -> Result<ProxyStatus> {
        self.filtered_proxy_status(Some(name), None).await?.into_values().flatten().next().ok_or(Error::NotFound)
    }

    pub async fn get_config(&self) -> Result<ConfigSnapshot> {
        let reply = self.get("/api/config").await?;
        // Only accept strong, single SHA-256 tags of the form rfrpc emits.
        let version = reply.etag.filter(|tag| {
            let bytes = tag.as_bytes();
            bytes.len() == 66 && bytes[0] == b'"' && bytes[65] == b'"'
                && bytes[1..65].iter().all(u8::is_ascii_hexdigit)
        });
        Ok(ConfigSnapshot {
            content: String::from_utf8(reply.data.to_vec()).map_err(|_| Error::InvalidResponse)?,
            version,
            endpoint: self.endpoint.clone(),
        })
    }

    /// Unconditional save, including on upstream frpc. Does not reload.
    pub async fn update_config(&self, content: &str) -> Result<()> {
        self.request(Method::PUT, "/api/config", content, None).await?;
        Ok(())
    }

    /// rfrpc extension. Never downgrade to an unconditional write on a conflict.
    pub async fn update_config_if_current(&self, snapshot: &ConfigSnapshot, content: &str) -> Result<()> {
        if !Arc::ptr_eq(&self.endpoint, &snapshot.endpoint) { return Err(Error::InvalidArgument); }
        let tag = snapshot.version.as_ref().ok_or(Error::Unversioned)?;
        // Official frpc ignores If-Match on its ordinary PUT. A dedicated
        // route also protects callers if the listener changed between calls.
        self.request(Method::PUT, "/api/config/conditional", content, Some(tag)).await?;
        Ok(())
    }

    pub async fn config_status(&self) -> Result<ConfigStatus> {
        let reply = self.get("/api/config/status").await?;
        let data: ConfigStatus = serde_json::from_slice(&reply.data).map_err(|_| Error::InvalidResponse)?;
        if (data.save == ConfigSave::None) != (data.save_attempts == 0)
            || (data.save == ConfigSave::None) != data.save_http_status.is_none()
            || (data.save == ConfigSave::Saved) != (data.save_http_status == Some(200))
            || (data.reload == ConfigReload::None) != (data.reload_attempts == 0)
            || (data.reload == ConfigReload::Accepted) != data.reload_revision.is_some()
            || data.applied_revision > data.desired_revision
            || data.reload_revision.is_some_and(|r| r > data.desired_revision) {
            return Err(Error::InvalidResponse);
        }
        Ok(data)
    }

    pub async fn reload(&self, strict: bool) -> Result<()> {
        let uri = if strict { "/api/reload?strictConfig=true" } else { "/api/reload" };
        self.get(uri).await?;
        Ok(())
    }

    /// Explicit rfrpc extension. An unsupported peer must never silently
    /// perform an ordinary route-only reload instead.
    pub async fn reload_with_dns(&self, strict: bool) -> Result<()> {
        let path = if strict { "/api/reload/dns?strictConfig=true" } else { "/api/reload/dns?strictConfig=false" };
        self.request(Method::POST, path, "", None).await?;
        Ok(())
    }

    pub async fn stop(&self) -> Result<()> {
        self.request(Method::POST, "/api/stop", "", None).await?;
        Ok(())
    }

    /// rfrpc extension. No fallback to immediate stop on an unsupported peer.
    pub async fn drain(&self, timeout_ms: u32) -> Result<DrainOutcome> {
        if !(1..=20_000).contains(&timeout_ms) { return Err(Error::InvalidArgument); }
        #[derive(Deserialize)]
        struct Response { outcome: DrainOutcome }
        let path = format!("/api/drain?timeoutMs={timeout_ms}");
        let reply = self.request(Method::POST, &path, "", None).await?;
        Ok(serde_json::from_slice::<Response>(&reply.data)
            .map_err(|_| Error::InvalidResponse)?.outcome)
    }

    /// Read rfrpc Ping/Pong status. Disconnected clients return no sample.
    pub async fn heartbeat(&self) -> Result<ClientHeartbeat> {
        let data: ClientHeartbeat = serde_json::from_slice(&self.get("/api/heartbeat").await?.data)
            .map_err(|_| Error::InvalidResponse)?;
        if data.connected != data.heartbeat.is_some()
            || data.connected != data.wire_protocol.is_some()
            || data.connected != data.transport_protocol.is_some()
            || data.heartbeat.as_ref().is_some_and(|hb| {
                hb.timeout_seconds.is_some() != hb.remaining_ms.is_some()
                    || (hb.timeout_seconds.is_some() && hb.interval_seconds.is_none())
                    || (hb.received > 0) != hb.last_pong_ms_ago.is_some()
            })
        {
            return Err(Error::InvalidResponse);
        }
        Ok(data)
    }

    /// Read the local yamux probe counters for the current rfrpc session.
    pub async fn keepalive(&self) -> Result<Value> {
        let data: Value = serde_json::from_slice(&self.get("/api/keepalive").await?.data)
            .map_err(|_| Error::InvalidResponse)?;
        if !data["connected"].is_boolean() || data.get("keepalive").is_none()
            || !(data["keepalive"].is_null() || data["keepalive"].is_object()) {
            return Err(Error::InvalidResponse);
        }
        Ok(data)
    }

    /// rfrpc extension. A name selects one visitor; after selects a cursor page.
    pub async fn paths(&self, name: Option<&str>, after: Option<&str>) -> Result<Value> {
        self.visitor_page("/api/paths", name, after).await
    }

    /// Live SUDP visitors with source limits, packet counts and drops by reason.
    pub async fn datagrams(&self, name: Option<&str>, after: Option<&str>) -> Result<Value> {
        self.visitor_page("/api/datagrams", name, after).await
    }

    async fn visitor_page(&self, base: &str, name: Option<&str>, after: Option<&str>) -> Result<Value> {
        let path = match (name, after) {
            (None, None) => base.to_owned(),
            (Some(n), None) if !n.is_empty() => format!("{base}?name={}", utf8_percent_encode(n, NON_ALPHANUMERIC)),
            (None, Some(n)) if !n.is_empty() => format!("{base}?after={}", utf8_percent_encode(n, NON_ALPHANUMERIC)),
            _ => return Err(Error::InvalidArgument),
        };
        let data: Value = serde_json::from_slice(&self.get(&path).await?.data).map_err(|_| Error::InvalidResponse)?;
        if !data["items"].is_array() { return Err(Error::InvalidResponse); }
        Ok(data)
    }
}

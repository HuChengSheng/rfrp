//! Read-only gateway inventory for native and explicit frp mode.
use crate::{Client, Error, Result};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::net::SocketAddr;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LiveMode { Native, Frp }

/// Public UDP packets observed by the gateway. Source and packet limits
/// are present on mappings. Older gateways omit the entire observation.
#[derive(Debug, Deserialize, Serialize)]
pub struct LiveUdp {
    pub active_sources: u64,
    pub expired_sources: u64,
    pub dropped_packets: u64,
    pub drops: UdpDrops,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_limit: Option<usize>,
    pub session_limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packet_limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct UdpDrops {
    pub proxy_limit: u64,
    pub session_limit: u64,
    pub request_too_large: u64,
    pub reply_too_large: u64,
    pub unknown_source: u64,
    pub address_mismatch: u64,
    pub send_error: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LiveSession {
    pub id: u64,
    pub client_id: String,
    pub run_id: String,
    pub since_unix: u64,
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_ports: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_ports_truncated: Option<bool>,
    pub wire_protocol: Option<String>,
    pub transport_protocol: Option<String>,
    pub transport_tls: Option<bool>,
    pub multiplexed: Option<bool>,
    pub ssh_auth: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_policy: Option<crate::PoolPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_work_connections: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewarmed_connections: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_demand_connections: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub udp: Option<LiveUdp>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LiveMapping {
    pub id: u64,
    pub client_id: String,
    pub run_id: String,
    pub since_unix: u64,
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    pub name: String,
    pub local_name: Option<String>,
    pub port: Option<u16>,
    #[serde(rename = "type")]
    pub kind: String,
    pub compression_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<crate::CompressionPolicy>,
    pub draining: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub udp: Option<LiveUdp>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LiveTraffic {
    pub sent_plain: Option<u64>,
    pub received_plain: Option<u64>,
    pub sent_framed: Option<u64>,
    pub received_framed: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LiveConnection {
    pub id: u64,
    pub mapping_id: u64,
    /// Original public ingress port. Private connections and older gateways omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Correlates this connection with both peers' native logs when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    pub client_id: String,
    pub run_id: String,
    pub since_unix: u64,
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    pub proxy: String,
    pub local_name: Option<String>,
    pub peer: SocketAddr,
    #[serde(rename = "type")]
    pub kind: String,
    pub compression_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<crate::CompressionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_path: Option<crate::PrivatePath>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_compression: Option<crate::CompressionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_compression: Option<crate::CompressionPolicy>,
    pub http_version: Option<String>,
    pub http_kind: Option<String>,
    pub traffic: Option<LiveTraffic>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct LivePage<T> {
    pub mode: LiveMode,
    pub instance_id: String,
    /// Revision of the queried list membership. Traffic may change independently.
    pub revision: u64,
    pub sampled_at_unix_ms: u64,
    pub client: Option<LiveSession>,
    pub mapping: Option<LiveMapping>,
    pub connection: Option<LiveConnection>,
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

/// Keep the same filters when continuing. A changed list or instance returns
/// Error::Conflict(409). An empty user selects global access in native mode
/// or the unnamed frp user, depending on the gateway mode.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveQuery<'a> {
    pub client: Option<&'a str>,
    pub user: Option<&'a str>,
    /// Public port filter for mapping and connection lists.
    pub port: Option<u16>,
    /// Exact proxy type for mapping and connection lists, e.g. "tcp" or "xtcp".
    pub kind: Option<&'a str>,
    pub mapping: Option<u64>,
    pub withdrawn: bool,
    pub instance: Option<&'a str>,
    pub cursor: Option<&'a str>,
}

impl<T> LivePage<T> {
    /// Pin a subsequent detail request to the instance that issued the ID.
    pub fn same_instance(&self) -> LiveQuery<'_> {
        LiveQuery { instance: Some(&self.instance_id), ..Default::default() }
    }
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

enum Row<'a> {
    Client(&'a LiveSession),
    Mapping(&'a LiveMapping),
    Connection(&'a LiveConnection),
}

impl Row<'_> {
    fn identity(&self) -> (u64, &str, &str, &str) {
        match self {
            Self::Client(c) => (c.id, &c.client_id, &c.run_id, c.user.as_deref().unwrap_or("")),
            Self::Mapping(m) => (m.id, &m.client_id, &m.run_id, m.user.as_deref().unwrap_or("")),
            Self::Connection(c) => (c.id, &c.client_id, &c.run_id, c.user.as_deref().unwrap_or("")),
        }
    }

    fn check(&self, q: LiveQuery<'_>, parent: Option<&LiveSession>, mapping: Option<&LiveMapping>) -> Result<u64> {
        let (id, client, run, user) = self.identity();
        if id == 0 || client.is_empty() || run.is_empty()
            || q.client.is_some_and(|c| c != client) || q.user.is_some_and(|u| u != user)
            || parent.is_some_and(|s| s.id >= id || s.client_id != client || s.run_id != run
                || s.user.as_deref().unwrap_or("") != user) {
            return Err(Error::InvalidResponse);
        }
        match self {
            Self::Mapping(m) if (q.port.is_some() && m.port != q.port)
                || q.kind.is_some_and(|ty| ty != m.kind) => return Err(Error::InvalidResponse),
            Self::Connection(c) if c.mapping_id == 0 || c.mapping_id >= id
                || q.kind.is_some_and(|ty| ty != c.kind)
                || c.port == Some(0) || (q.port.is_some() && c.port != q.port)
                || q.mapping.is_some_and(|m| c.mapping_id != m)
                || mapping.is_some_and(|m| m.id != c.mapping_id || m.client_id != client || m.run_id != run
                    || (c.port.is_some() && c.port != m.port)
                    || m.user.as_deref().unwrap_or("") != user || m.kind != c.kind || m.name != c.proxy)
                => return Err(Error::InvalidResponse),
            _ => {}
        }
        Ok(id)
    }
}

impl Client {
    async fn live<T: DeserializeOwned>(&self, resource: &str, id: Option<u64>, q: LiveQuery<'_>,
                                       row: for<'a> fn(&'a T) -> Row<'a>) -> Result<LivePage<T>> {
        if id == Some(0) || q.client == Some("") || q.port == Some(0) || q.mapping == Some(0)
            || q.instance.is_some_and(|s| !hex(s, 32)) || q.cursor.is_some_and(|s| !hex(s, 80))
            || id.is_some() && (q.client.is_some() || q.user.is_some() || q.port.is_some()
                || q.mapping.is_some() || q.withdrawn || (resource == "connections" && q.cursor.is_some()))
            || q.kind.is_some_and(|ty| !crate::PROXY_TYPES.contains(&ty) && !matches!(ty,"ptcp"|"pudp"|"vnet"))
            || (q.port.is_some() || q.kind.is_some()) && (id.is_some() || !matches!(resource, "mappings" | "connections"))
            || (q.mapping.is_some() || q.withdrawn) && resource != "connections" {
            return Err(Error::InvalidArgument);
        }
        let mut uri = format!("/api/rfrp/v2/{resource}");
        if let Some(id) = id { uri.push_str(&format!("/{id}")); }
        let mut args = Vec::new();
        if let Some(c) = q.client { args.push(format!("client={}", utf8_percent_encode(c, NON_ALPHANUMERIC))); }
        if let Some(u) = q.user { args.push(format!("user={}", utf8_percent_encode(u, NON_ALPHANUMERIC))); }
        if let Some(p) = q.port { args.push(format!("port={p}")); }
        if let Some(ty) = q.kind { args.push(format!("type={ty}")); }
        if let Some(m) = q.mapping { args.push(format!("mapping={m}")); }
        if q.withdrawn { args.push("withdrawn=1".into()); }
        if let Some(s) = q.instance { args.push(format!("instance={s}")); }
        if let Some(c) = q.cursor { args.push(format!("cursor={c}")); }
        if !args.is_empty() { uri.push('?'); uri.push_str(&args.join("&")); }
        let page: LivePage<T> = serde_json::from_slice(&self.get(&uri).await?.data)
            .map_err(|_| Error::InvalidResponse)?;
        if !hex(&page.instance_id, 32) || q.instance.is_some_and(|s| s != page.instance_id)
            || page.items.len() > 100 {
            return Err(Error::InvalidResponse);
        }
        let parent = page.client.as_ref();
        let mapping = page.mapping.as_ref();
        let connection = page.connection.as_ref();
        let valid = match (resource, id) {
            (_, None) => parent.is_none() && mapping.is_none() && connection.is_none(),
            ("clients", Some(n)) => parent.is_some_and(|c| c.id == n) && mapping.is_none() && connection.is_none(),
            ("mappings", Some(n)) => mapping.is_some_and(|m| m.id == n) && connection.is_none(),
            ("connections", Some(n)) => connection.is_some_and(|c| c.id == n) && page.items.is_empty(),
            _ => false,
        };
        if !valid { return Err(Error::InvalidResponse); }
        if let Some(c) = parent { Row::Client(c).check(q, None, None)?; }
        if let Some(m) = mapping { Row::Mapping(m).check(q, parent, None)?; }
        if let Some(c) = connection { Row::Connection(c).check(q, parent, mapping)?; }
        let mut previous = q.cursor.and_then(|s| u64::from_str_radix(&s[..16], 16).ok()).unwrap_or(0);
        for item in &page.items {
            let n = row(item).check(q, parent, mapping)?;
            if n <= previous { return Err(Error::InvalidResponse); }
            previous = n;
        }
        if page.next_cursor.as_deref().is_some_and(|c| page.items.len() != 100 || !hex(c, 80)
            || u64::from_str_radix(&c[..16], 16).ok() != Some(previous)) {
            return Err(Error::InvalidResponse);
        }
        Ok(page)
    }

    pub async fn live_clients(&self, q: LiveQuery<'_>) -> Result<LivePage<LiveSession>> {
        self.live("clients", None, q, |v| Row::Client(v)).await
    }
    pub async fn live_client(&self, id: u64, q: LiveQuery<'_>) -> Result<LivePage<LiveMapping>> {
        self.live("clients", Some(id), q, |v| Row::Mapping(v)).await
    }
    pub async fn live_mappings(&self, q: LiveQuery<'_>) -> Result<LivePage<LiveMapping>> {
        self.live("mappings", None, q, |v| Row::Mapping(v)).await
    }
    pub async fn live_mapping(&self, id: u64, q: LiveQuery<'_>) -> Result<LivePage<LiveConnection>> {
        self.live("mappings", Some(id), q, |v| Row::Connection(v)).await
    }
    pub async fn live_connections(&self, q: LiveQuery<'_>) -> Result<LivePage<LiveConnection>> {
        self.live("connections", None, q, |v| Row::Connection(v)).await
    }
    pub async fn live_connection(&self, id: u64, q: LiveQuery<'_>) -> Result<LivePage<LiveConnection>> {
        self.live("connections", Some(id), q, |v| Row::Connection(v)).await
    }
}

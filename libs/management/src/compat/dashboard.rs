//! Read-only frps v0.72.0 dashboard v2. These pages include offline records.
//! Arbitrary proxy metadata and annotations are intentionally omitted.
use crate::{Client, Error, Result};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub struct Query<'a> {
    pub page: u64,
    pub page_size: u16,
    pub search: Option<&'a str>,
    /// Some("") selects the unnamed user. None includes all users.
    pub user: Option<&'a str>,
    pub client_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub online: Option<bool>,
    pub kind: Option<&'a str>,
}

impl Default for Query<'_> {
    fn default() -> Self {
        Self { page: 1, page_size: 50, search: None, user: None, client_id: None,
               run_id: None, online: None, kind: None }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub total: u64,
    pub page: u64,
    pub page_size: u16,
    pub items: Vec<T>,
}

impl<T> Page<T> {
    pub fn next_page(&self) -> Option<u64> {
        (self.page.checked_mul(self.page_size.into())? < self.total).then(|| self.page + 1)
    }
}

#[derive(Deserialize, Serialize)]
pub struct System {
    pub version: String,
    pub config: Config,
    pub status: Status,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub bind_port: u16,
    #[serde(rename = "vhostHTTPPort")]
    pub vhost_http_port: u16,
    #[serde(rename = "vhostHTTPSPort")]
    pub vhost_https_port: u16,
    #[serde(rename = "tcpmuxHTTPConnectPort")]
    pub tcpmux_http_connect_port: u16,
    pub kcp_bind_port: u16,
    pub quic_bind_port: u16,
    pub subdomain_host: String,
    pub max_pool_count: i64,
    pub max_ports_per_client: i64,
    pub heartbeat_timeout: i64,
    pub allow_ports_str: String,
    pub tls_force: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub total_traffic_in: u64,
    pub total_traffic_out: u64,
    pub cur_conns: u64,
    pub client_counts: u64,
    pub proxy_type_count: BTreeMap<String, u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub user: String,
    pub client_count: u64,
    pub proxy_count: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub key: String,
    pub user: String,
    #[serde(rename = "clientID")]
    pub client_id: String,
    #[serde(rename = "runID")]
    pub run_id: String,
    pub version: Option<String>,
    pub wire_protocol: Option<String>,
    pub hostname: String,
    #[serde(rename = "clientIP")]
    pub client_ip: Option<String>,
    pub first_connected_at: i64,
    pub last_connected_at: i64,
    pub disconnected_at: Option<i64>,
    pub online: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Detail {
    #[serde(flatten)]
    pub agent: Agent,
    pub status: AgentStatus,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub phase: Phase,
    pub cur_conns: u64,
    pub proxy_count: u64,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Phase { Online, Offline }

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyStatus {
    pub phase: Phase,
    pub today_traffic_in: u64,
    pub today_traffic_out: u64,
    pub cur_conns: u64,
    pub last_start_at: Option<i64>,
    pub last_close_at: Option<i64>,
}

#[derive(Deserialize, Serialize)]
pub struct Proxy {
    pub name: String,
    pub user: String,
    #[serde(rename = "clientID")]
    pub client_id: String,
    pub status: ProxyStatus,
    /// Missing for rfrps read-only viewers. Offline records have no route parameters.
    pub spec: Option<Spec>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Spec {
    #[serde(rename = "type")]
    pub kind: String,
    pub remote_port: Option<u16>,
    pub custom_domains: Vec<String>,
    pub subdomain: Option<String>,
    pub locations: Vec<String>,
    pub host_header_rewrite: Option<String>,
    pub multiplexer: Option<String>,
    #[serde(rename = "routeByHTTPUser")]
    pub route_by_http_user: Option<String>,
    pub transport: Option<Transport>,
    pub group: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transport {
    pub use_encryption: bool,
    pub use_compression: bool,
    pub bandwidth_limit: String,
    pub bandwidth_limit_mode: String,
}

/// Mapping types recognized by the dashboard and live resource queries.
use crate::PROXY_TYPES as TYPES;

impl<'de> Deserialize<'de> for Spec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Route {
            remote_port: Option<u16>,
            #[serde(default)]
            custom_domains: Vec<String>,
            subdomain: Option<String>,
            #[serde(default)]
            locations: Vec<String>,
            host_header_rewrite: Option<String>,
            multiplexer: Option<String>,
            #[serde(rename = "routeByHTTPUser")]
            route_by_http_user: Option<String>,
            transport: Option<Transport>,
            load_balancer: Option<Balancer>,
        }
        #[derive(Deserialize)]
        struct Balancer { group: String }
        let mut spec = Value::deserialize(d)?;
        let kind = spec["type"].as_str().filter(|kind| TYPES.contains(kind))
            .ok_or_else(|| D::Error::custom("unknown proxy type"))?.to_owned();
        if !spec[&kind].is_object() || TYPES.iter().any(|k| *k != kind && spec.get(*k).is_some()) {
            return Err(D::Error::custom("inconsistent proxy type"));
        }
        let route: Route = serde_json::from_value(spec[&kind].take()).map_err(D::Error::custom)?;
        Ok(Self { kind, remote_port: route.remote_port, custom_domains: route.custom_domains,
            subdomain: route.subdomain, locations: route.locations, host_header_rewrite: route.host_header_rewrite,
            multiplexer: route.multiplexer, route_by_http_user: route.route_by_http_user,
            transport: route.transport, group: route.load_balancer.map(|v| v.group) })
    }
}

#[derive(Deserialize, Serialize)]
pub struct Traffic {
    pub name: String,
    pub unit: String,
    pub granularity: String,
    pub history: [Day; 7],
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Day {
    pub date: String,
    pub traffic_in: u64,
    pub traffic_out: u64,
}

fn encode(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

fn segment(name: &str) -> Result<String> {
    if name.is_empty() || matches!(name, "." | "..") || name.chars().any(char::is_control) {
        return Err(Error::InvalidArgument);
    }
    Ok(encode(name))
}

impl Query<'_> {
    fn uri(&self, resource: &str) -> Result<String> {
        if self.page == 0 || !(1..=200).contains(&self.page_size)
            || self.page > i64::MAX as u64 / u64::from(self.page_size)
            || self.client_id == Some("") || self.run_id == Some("")
            || (self.run_id.is_some() && resource != "clients")
            || self.kind.is_some_and(|k| resource != "proxies" || !TYPES.contains(&k))
            || (resource == "users" && (self.user.is_some() || self.client_id.is_some() || self.online.is_some())) {
            return Err(Error::InvalidArgument);
        }
        let status = self.online.map(|v| if v { "online" } else { "offline" });
        let mut uri = format!("{resource}?page={}&pageSize={}", self.page, self.page_size);
        for (key, value) in [("q",self.search), ("user",self.user), ("clientID",self.client_id),
                             ("runID",self.run_id), ("status",status), ("type",self.kind)] {
            if let Some(value) = value { uri.push_str(&format!("&{key}={}", encode(value))); }
        }
        Ok(uri)
    }

    fn matches(&self, user: &str, client: &str, online: bool) -> bool {
        self.user.is_none_or(|s| s == user) && self.client_id.is_none_or(|s| s == client)
            && self.online.is_none_or(|s| s == online)
    }
}

impl Client {
    async fn dashboard_read<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let reply = self.get(&format!("/api/v2/{path}")).await?;
        let mut envelope = rfrp_json::parse(&reply.data).map_err(|_| Error::InvalidResponse)?;
        if envelope["code"] != 200 || envelope["msg"] != "success" || envelope["data"].is_null() {
            return Err(Error::InvalidResponse);
        }
        serde_json::from_value(envelope["data"].take()).map_err(|_| Error::InvalidResponse)
    }

    async fn dashboard_page<T: DeserializeOwned>(&self, resource: &str, q: Query<'_>) -> Result<Page<T>> {
        let page: Page<T> = self.dashboard_read(&q.uri(resource)?).await?;
        let start = (q.page - 1) * u64::from(q.page_size);
        if page.page != q.page || page.page_size != q.page_size
            || page.items.len() as u64 != page.total.saturating_sub(start).min(q.page_size.into()) {
            return Err(Error::InvalidResponse);
        }
        Ok(page)
    }

    pub async fn dashboard_info(&self) -> Result<System> {
        self.dashboard_read("system/info").await
    }

    pub async fn dashboard_users(&self, q: Query<'_>) -> Result<Page<User>> {
        self.dashboard_page("users", q).await
    }

    pub async fn dashboard_clients(&self, q: Query<'_>) -> Result<Page<Agent>> {
        let page: Page<Agent> = self.dashboard_page("clients", q).await?;
        if page.items.iter().any(|a| a.key.is_empty() || !q.matches(&a.user, &a.client_id, a.online)
            || q.run_id.is_some_and(|r| r != a.run_id)) { return Err(Error::InvalidResponse); }
        Ok(page)
    }

    /// Pass a user when selecting a potentially ambiguous key. Verify it
    /// locally too, as the official detail endpoint ignores this parameter.
    pub async fn dashboard_client(&self, key: &str, user: Option<&str>) -> Result<Detail> {
        let mut path = format!("clients/{}", segment(key)?);
        if let Some(u) = user { path.push_str(&format!("?user={}", encode(u))); }
        let detail: Detail = self.dashboard_read(&path).await?;
        if detail.agent.key != key || user.is_some_and(|u| u != detail.agent.user)
            || detail.agent.online != (detail.status.phase == Phase::Online) {
            return Err(Error::InvalidResponse);
        }
        Ok(detail)
    }

    pub async fn dashboard_proxies(&self, q: Query<'_>) -> Result<Page<Proxy>> {
        let page: Page<Proxy> = self.dashboard_page("proxies", q).await?;
        if page.items.iter().any(|p| p.name.is_empty()
            || !q.matches(&p.user, &p.client_id, p.status.phase == Phase::Online)
            || q.kind.is_some_and(|kind| p.spec.as_ref().is_some_and(|s| s.kind != kind))) {
            return Err(Error::InvalidResponse);
        }
        Ok(page)
    }

    pub async fn dashboard_proxy(&self, name: &str) -> Result<Proxy> {
        let proxy: Proxy = self.dashboard_read(&format!("proxies/{}", segment(name)?)).await?;
        if proxy.name != name { return Err(Error::InvalidResponse); }
        Ok(proxy)
    }

    pub async fn dashboard_traffic(&self, name: &str) -> Result<Traffic> {
        let row: Traffic = self.dashboard_read(&format!("proxies/{}/traffic", segment(name)?)).await?;
        if row.name != name || row.unit != "bytes" || row.granularity != "day" {
            return Err(Error::InvalidResponse);
        }
        let mut previous: Option<jiff::civil::Date> = None;
        for point in &row.history {
            let day = point.date.parse::<jiff::civil::Date>().map_err(|_| Error::InvalidResponse)?;
            if day.to_string() != point.date || previous.is_some_and(|d| d.tomorrow().ok() != Some(day)) {
                return Err(Error::InvalidResponse);
            }
            previous = Some(day);
        }
        Ok(row)
    }
}

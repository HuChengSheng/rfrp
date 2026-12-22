//! Read-only native rfrps resources. IDs are scoped to one gateway process.
use crate::{Client, Error, Result};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::net::SocketAddr;

/// Native sender policy. Both Auto and On may still emit uncompressed frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionPolicy { Off, Auto, On }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PrivatePath { Pending, Direct, Relay }

/// Work connection policy observed by the gateway in the current session.
#[derive(Debug, Deserialize, Serialize)]
pub struct PoolPolicy {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automatic: bool,
    /// None until a legacy native peer sends its first standby request.
    pub requested: Option<u64>,
    pub limit: u64,
    pub dynamic: bool,
    /// Zero at login for dynamic native sessions, absent for fixed policies.
    pub revision: Option<u64>,
    /// Gateway-wide ceiling revision, only for sessions that negotiated live limit changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_revision: Option<u64>,
    /// A new target is installed and awaits a client acknowledgement.
    pub pending: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Session {
    pub id: u64,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_ports: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_ports_truncated: Option<bool>,
    pub run_id: String,
    pub since_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_policy: Option<PoolPolicy>,
    /// Negotiated idle work connection target. Older gateways omit pool statistics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_work_connections: Option<usize>,
    /// Assignments from the pool since the start of this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewarmed_connections: Option<u64>,
    /// Requests for a new work connection since the start of this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_demand_connections: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Mapping {
    pub id: u64,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    pub run_id: String,
    pub since_unix: u64,
    pub name: String,
    /// Private services have no public listener.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(rename = "type")]
    pub kind: String,
    pub compression_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<CompressionPolicy>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ConnectionTraffic {
    /// Application bytes toward the agent and toward the visitor, respectively.
    pub sent_plain: u64,
    pub received_plain: u64,
    /// Native frame bytes, including frame headers and excluding TLS.
    pub sent_framed: u64,
    pub received_framed: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Connection {
    pub id: u64,
    /// Public ingress at the time the stream was opened. Older versions omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Original registration within this gateway process. Older versions omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mapping_id: Option<u64>,
    /// Correlates this connection with both peers' native logs when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    pub run_id: String,
    pub since_unix: u64,
    pub proxy: String,
    pub peer: SocketAddr,
    #[serde(rename = "type")]
    pub kind: String,
    pub compression_enabled: bool,
    /// Captured on admission, even if the service has since been reloaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<CompressionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_path: Option<PrivatePath>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_compression: Option<CompressionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_compression: Option<CompressionPolicy>,
    /// Older gateway versions omit the live counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traffic: Option<ConnectionTraffic>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Page<T> {
    pub client: Option<Session>,
    pub mapping: Option<Mapping>,
    pub connection: Option<Connection>,
    pub items: Vec<T>,
    pub next_after: Option<u64>,
    /// Gateway-wide native usage, independent of pagination on the v1 clients list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_sessions_used: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_limit: Option<usize>,
    /// Maximum registered services per native session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_limit: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Connected,
    Disconnected,
    Registered,
    Withdrawn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventResource {
    Client,
    Proxy,
}

/// A lifecycle record can outlive its session or mapping.
#[derive(Debug, Deserialize, Serialize)]
pub struct Event {
    pub id: u64,
    pub occurred_unix: u64,
    pub event: EventKind,
    pub resource: EventResource,
    pub resource_id: u64,
    /// Numeric client record ID in this gateway instance. Older servers
    /// may omit it. Unlike run_id this does not survive a new login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login_id: Option<u64>,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    pub run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_tls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiplexed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_protocol: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct EventPage {
    pub items: Vec<Event>,
    /// Pass this ID to fetch older events for the same filter.
    pub next_after: Option<u64>,
    /// Total records evicted from the gateway's bounded process history.
    pub discarded: u64,
}

#[derive(Clone, Copy)]
enum EventFilter<'a> {
    All,
    Client(&'a str),
    Mapping(u64),
    Login(u64),
}

impl Client {
    /// Newest first. A nonzero cursor excludes that event and all newer ones.
    pub async fn events(&self, client: Option<&str>, after: Option<u64>) -> Result<EventPage> {
        self.event_page(client.map_or(EventFilter::All, EventFilter::Client), after).await
    }

    /// Events for one registration, including its withdrawal if still retained.
    /// Use Mapping.id or Connection.mapping_id from the same gateway process.
    pub async fn mapping_events(&self, mapping_id: u64, after: Option<u64>) -> Result<EventPage> {
        self.event_page(EventFilter::Mapping(mapping_id), after).await
    }

    /// One login's lifecycle, including its mapping registrations and withdrawals.
    /// Pass Session.id from the same gateway process, never a protocol run_id.
    pub async fn login_events(&self, login_id: u64, after: Option<u64>) -> Result<EventPage> {
        self.event_page(EventFilter::Login(login_id), after).await
    }

    async fn event_page(&self, filter: EventFilter<'_>, after: Option<u64>) -> Result<EventPage> {
        let mut uri = String::from("/api/rfrp/v1/events");
        match filter {
            EventFilter::All => {}
            EventFilter::Client("") | EventFilter::Mapping(0) | EventFilter::Login(0) => return Err(Error::InvalidArgument),
            EventFilter::Login(id) => uri.push_str(&format!("?login={id}")),
            EventFilter::Client(id) => {
                uri.push_str("?client=");
                uri.push_str(&utf8_percent_encode(id, NON_ALPHANUMERIC).to_string());
            }
            EventFilter::Mapping(id) => uri.push_str(&format!("?mapping={id}")),
        }
        if let Some(cursor) = after {
            uri.push(if matches!(filter, EventFilter::All) { '?' } else { '&' });
            uri.push_str(&format!("after={cursor}"));
        }
        let page: EventPage = serde_json::from_slice(&self.get(&uri).await?.data)
            .map_err(|_| Error::InvalidResponse)?;
        if page.items.len() > 100 {
            return Err(Error::InvalidResponse);
        }
        let mut previous = after.filter(|&id| id != 0);
        for item in &page.items {
            // Reject the whole page if an older gateway ignored the filter.
            let selected = match filter {
                EventFilter::All => true,
                EventFilter::Client(id) => item.client_id == id,
                EventFilter::Login(id) => item.login_id == Some(id) && match item.resource {
                    EventResource::Client => item.resource_id == id &&
                        matches!(item.event, EventKind::Connected | EventKind::Disconnected),
                    EventResource::Proxy => item.resource_id > id &&
                        matches!(item.event, EventKind::Registered | EventKind::Withdrawn),
                },
                EventFilter::Mapping(id) => item.resource == EventResource::Proxy && item.resource_id == id
                    && matches!(item.event, EventKind::Registered | EventKind::Withdrawn),
            };
            if !selected || item.id == 0 || previous.is_some_and(|id| item.id >= id) {
                return Err(Error::InvalidResponse);
            }
            previous = Some(item.id);
        }
        if page.next_after.is_some() && page.next_after != page.items.last().map(|item| item.id) {
            return Err(Error::InvalidResponse);
        }
        Ok(page)
    }

    async fn resources<T: DeserializeOwned>(&self, resource: &str, id: Option<u64>, after: Option<u64>, port: Option<u16>) -> Result<Page<T>> {
        let mut uri = format!("/api/rfrp/v1/{resource}");
        if let Some(id) = id { uri.push_str(&format!("/{id}")); }
        if let Some(cursor) = after { uri.push_str(&format!("?after={cursor}")); }
        if let Some(port) = port {
            uri.push(if after.is_some() { '&' } else { '?' });
            uri.push_str(&format!("port={port}"));
        }
        self.read_page(&uri, resource, id, after).await
    }

    async fn read_page<T: DeserializeOwned>(&self, uri: &str, resource: &str, id: Option<u64>, after: Option<u64>) -> Result<Page<T>> {
        let page: Page<T> = serde_json::from_slice(&self.get(uri).await?.data).map_err(|_| Error::InvalidResponse)?;
        if page.items.len() > 100 || page.next_after.is_some_and(|n| n <= after.unwrap_or(0)) {
            return Err(Error::InvalidResponse);
        }
        if let Some(id) = id {
            let actual = match resource {
                "clients" => page.client.as_ref().map(|c| c.id),
                "mappings" => page.mapping.as_ref().map(|m| m.id),
                _ => page.connection.as_ref().map(|c| c.id),
            };
            if actual != Some(id) { return Err(Error::InvalidResponse); }
        }
        Ok(page)
    }

    pub async fn clients(&self, after: Option<u64>) -> Result<Page<Session>> {
        self.resources("clients", None, after, None).await
    }

    pub async fn client(&self, id: u64, after: Option<u64>) -> Result<Page<Mapping>> {
        self.resources("clients", Some(id), after, None).await
    }

    pub async fn mappings(&self, port: Option<u16>, after: Option<u64>) -> Result<Page<Mapping>> {
        self.resources("mappings", None, after, port).await
    }

    pub async fn mapping(&self, id: u64, after: Option<u64>) -> Result<Page<Connection>> {
        self.resources("mappings", Some(id), after, None).await
    }

    pub async fn connections(&self, after: Option<u64>) -> Result<Page<Connection>> {
        self.resources("connections", None, after, None).await
    }

    /// Restrict native connections to the original gateway port, including withdrawn registrations.
    pub async fn connections_by_port(&self, port: u16, after: Option<u64>) -> Result<Page<Connection>> {
        self.filtered_connections(None, false, Some(port), after).await
    }

    /// Live flows still associated with a specific original registration,
    /// including after the mapping detail itself has become unavailable.
    pub async fn mapping_connections(&self, mapping_id: u64, after: Option<u64>) -> Result<Page<Connection>> {
        self.filtered_connections(Some(mapping_id), false, None, after).await
    }

    /// Only flows whose original registration was withdrawn. The mapping
    /// argument optionally restricts the page to a single registration.
    pub async fn withdrawn_connections(&self, mapping: Option<u64>, after: Option<u64>) -> Result<Page<Connection>> {
        self.filtered_connections(mapping, true, None, after).await
    }

    async fn filtered_connections(&self, mapping: Option<u64>, withdrawn: bool, port: Option<u16>, after: Option<u64>) -> Result<Page<Connection>> {
        if mapping == Some(0) || port == Some(0) { return Err(Error::InvalidArgument); }
        let mut args = Vec::new();
        if let Some(port) = port { args.push(format!("port={port}")); }
        if let Some(id) = mapping { args.push(format!("mapping={id}")); }
        if withdrawn { args.push("withdrawn=1".to_owned()); }
        if let Some(id) = after { args.push(format!("after={id}")); }
        let uri = format!("/api/rfrp/v1/connections?{}", args.join("&"));
        let page: Page<Connection> = self.read_page(&uri, "connections", None, after).await?;
        let mut previous = after.unwrap_or(0);
        for row in &page.items {
            if row.id <= previous || row.mapping_id.unwrap_or(0) == 0
                || (mapping.is_some() && row.mapping_id != mapping)
                || (port.is_some() && row.port != port) {
                return Err(Error::InvalidResponse);
            }
            previous = row.id;
        }
        if page.next_after.is_some_and(|id| id != previous) { return Err(Error::InvalidResponse); }
        Ok(page)
    }

    pub async fn connection(&self, id: u64) -> Result<Page<Connection>> {
        self.resources("connections", Some(id), None, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::{Mapping, Page, Session};
    use serde_json::json;

    #[test]
    fn session_without_pool_counters_round_trips_on_older_gateways() {
        let legacy = json!({"id": 1, "client_id":"nas", "run_id":"a", "since_unix": 10});
        let session: Session = serde_json::from_value(legacy.clone()).unwrap();
        assert!(session.pool_count.is_none());
        assert!(session.pool_policy.is_none());
        assert_eq!(serde_json::to_value(session).unwrap(), legacy);
    }

    #[test]
    fn client_page_preserves_optional_native_limits_without_adding_fields_to_other_lists() {
        let empty = json!({"client":null, "mapping":null, "connection":null, "items":[], "next_after":null});
        let old: Page<Session> = serde_json::from_value(empty.clone()).unwrap();
        let mappings: Page<Mapping> = serde_json::from_value(empty.clone()).unwrap();
        assert_eq!(serde_json::to_value(old).unwrap(), empty);
        assert_eq!(serde_json::to_value(mappings).unwrap(), empty);

        let mut current = empty;
        current["native_sessions_used"] = json!(0);
        current["native_session_limit"] = json!(64);
        current["service_limit"] = json!(32);
        let page: Page<Session> = serde_json::from_value(current.clone()).unwrap();
        assert_eq!(page.native_sessions_used, Some(0));
        assert_eq!(page.native_session_limit, Some(64));
        assert_eq!(page.service_limit, Some(32));
        assert_eq!(serde_json::to_value(page).unwrap(), current);
    }
}

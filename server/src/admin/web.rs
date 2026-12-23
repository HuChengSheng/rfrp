use super::{Query, Record, State};
use serde_json::Value;
mod usage;
pub(super) use usage::Usage;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    Clients,
    Mappings,
    Connections,
    Events,
    Client(u64),
    Mapping(u64),
    Connection(u64),
}

pub(crate) struct Page {
    pub status: Value,
    pub client: Option<Value>,
    pub mapping: Option<Value>,
    pub connection: Option<Value>,
    pub list: Value,
    pub missing: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Filters {
    pub(crate) after: u64,
    pub(crate) port: Option<u16>,
    pub(crate) proxy_type: Option<String>,
    pub(crate) client: Option<String>,
    pub(crate) user: Option<String>,
    pub(crate) local_name: Option<String>,
    pub(crate) mapping: Option<u64>,
    pub(crate) login: Option<u64>,
    pub(crate) withdrawn: bool,
    pub(crate) transport: Option<String>,
}

impl State {
    pub(crate) fn console_counts(&self) -> [u64; 4] {
        let r = self.inner.lock().unwrap();
        [super::live::now_ms(), r.sessions.len() as u64, r.proxies.len() as u64, r.connections.values().filter(|r| !r.idle_http()).count() as u64]
    }

    pub(crate) fn console_status(&self, info: &Value) -> Value {
        let stats = self.inner.lock().unwrap().stats(info["mode"] == "native");
        let mut data = self.render_status(info, &stats);
        self.add_port_usage(&mut data);
        data
    }

    pub(crate) fn web_page(&self, view: View, filters: &Filters, info: &Value) -> Page {
        self.page_for(view, filters, info, None).expect("unguarded web query")
    }

    pub(crate) fn live_page(&self, view: View, filters: &Filters, info: &Value,
                            scope: &str, cursor: Option<&str>) -> anyhow::Result<Page> {
        self.page_for(view, filters, info, Some((scope, cursor)))
    }

    fn page_for(&self, view: View, filters: &Filters, info: &Value,
                live: Option<(&str, Option<&str>)>) -> anyhow::Result<Page> {
        let mut query = Query {
            after: filters.after, port: filters.port, mapping_id: filters.mapping, login_id: filters.login,
            withdrawn: filters.withdrawn,
            transport: filters.transport.clone(), client: filters.client.clone(), user: filters.user.clone(),
            local_name: filters.local_name.clone(), proxy_type: filters.proxy_type.clone(), ..Query::default()
        };
        let registry = self.inner.lock().unwrap();
        let stats = registry.stats(info["mode"] == "native");
        if view == View::Events {
            let recent = registry.events.page(&query);
            drop(registry);
            return Ok(Page {
                status: self.render_status(info, &stats), client: None, mapping: None, connection: None,
                list: recent.render(), missing: false,
            });
        }
        let connection = match view {
            View::Connection(id) => registry.connections.get(&id),
            _ => None,
        }.cloned();
        let mapping = match view {
            View::Mapping(id) => registry.proxies.get(&id),
            View::Connection(_) => connection.as_ref()
                .and_then(|c| registry.proxies.get(&c.value["mapping_id"].as_u64()?)),
            _ => None,
        }.cloned();
        let client = match view {
            View::Client(id) => registry.sessions.get(&id),
            _ => connection.as_ref().or(mapping.as_ref())
                .and_then(|r| registry.sessions.get(&r.login_id?)),
        }.cloned();
        // Only the console detail route may read a closed snapshot. Keep the
        // live and external APIs strictly live, including connection counts.
        let closed = match view {
            View::Connection(id) if connection.is_none() && live.is_some_and(|(scope,_)| scope == "console-connection") =>
                registry.usage.as_ref().and_then(|u| u.closed(id)),
            _ => None,
        };
        let missing = match view {
            View::Client(_) => client.is_none(),
            View::Mapping(_) => mapping.is_none(),
            View::Connection(_) => connection.is_none() && closed.is_none(),
            _ => false,
        };
        query.command = match view {
            View::Clients => "clients",
            View::Client(_) | View::Mappings => "proxies",
            _ => "connections",
        }.into();
        if let Some(parent) = mapping.as_ref().or(client.as_ref()) {
            query.session = parent.value["run_id"].as_str().map(str::to_owned);
            query.client = Some(parent.client_id.to_string());
            query.after = filters.after.max(parent.value["id"].as_u64().unwrap_or(0));
        }
        if let Some(m) = &mapping {
            query.proxy = m.value["name"].as_str().map(str::to_owned);
            query.mapping_id = m.value["id"].as_u64();
        }
        let (list, sample) = if let Some((scope, cursor)) = live {
            if missing && cursor.is_some() { anyhow::bail!("parent retired"); }
            if missing || matches!(view, View::Connection(_)) {
                (None, None)
            } else {
                query.cursor = cursor.map(str::to_owned);
                let (page, stamp) = self.select_live(&registry, &query, scope)?;
                (Some(page), Some(stamp))
            }
        } else {
            ((!missing && !matches!(view, View::Connection(_))).then(|| registry.select(&query)), None)
        };
        let usage = client.as_deref().filter(|_| info["mode"] == "frp")
            .map(|session| registry.index.usage(session));
        drop(registry);
        let mut client = client.as_deref().map(Record::client_detail);
        if let (Some(row), Some(usage)) = (&mut client, usage) {
            usage.annotate(row);
            row["proxy_limit"] = info["rfrpMaxProxiesPerClient"].clone();
            row["udp_source_limit"] = info["rfrpMaxUdpSourcesPerClient"].clone();
            if let Some(udp) = row.get_mut("udp") {
                udp["session_limit"] = info["rfrpMaxUdpSourcesPerClient"].clone();
            }
            row["port_limit"] = info["maxPortsPerClient"].as_i64().filter(|&n| n > 0).into();
        }
        let monitor = live.is_some_and(|(scope,_)| scope == "monitor") && view == View::Clients;
        let mut list = list.map_or(Value::Null, |page| page.render_page(query.command == "clients", info, monitor));
        if let Some(sample) = sample { sample.annotate(&mut list); }
        Ok(Page {
            status: self.render_status(info, &stats), missing,
            client,
            mapping: mapping.as_deref().map(Record::render),
            connection: connection.as_deref().map(Record::render).or(closed),
            list,
        })
    }
}

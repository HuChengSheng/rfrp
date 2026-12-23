//! Per-port history is opt-in. Live rows use the same progress as the gateway totals.
use super::{Kind, ProxyType, Record, Registry};
use serde::Serialize;
use std::collections::BTreeMap;

type Key = (u16, &'static str);

#[derive(Default, Clone, Copy, Serialize)]
pub(in crate::admin) struct Totals {
    up: u64,
    down: u64,
    active: u64,
    completed: u64,
    mappings: u64,
}

impl Totals {
    fn add(&mut self, up: u64, down: u64) {
        self.up = self.up.saturating_add(up);
        self.down = self.down.saturating_add(down);
    }
}

impl Record {
    fn port_key(&self) -> Option<Key> {
        let ty = match self.kind {
            Kind::Connection(ty) | Kind::Proxy(ty) => ty,
            Kind::Session => return None,
        };
        let port = u16::try_from(self.value["port"].as_u64()?).ok()?;
        (port != 0).then_some((port, ty.as_str()))
    }
}

#[derive(Default)]
pub(in crate::admin) struct PortTotals(BTreeMap<Key, Totals>);

impl PortTotals {
    pub(in crate::admin) fn close(&mut self, row: &Record, up: u64, down: u64) {
        if let Some(key) = row.port_key() {
            let entry = self.0.entry(key).or_default();
            entry.add(up, down);
            entry.completed = entry.completed.saturating_add(1);
        }
    }
}

impl Registry {
    pub(in crate::admin) fn port_totals(
        &self, port: Option<u16>, after: u16, page: usize,
    ) -> BTreeMap<Key, Totals> {
        let mut totals = BTreeMap::new();
        let include = |p: u16| p > after && port.is_none_or(|wanted| wanted == p);
        if let Some(ports) = &self.ports {
            for (&k, &v) in ports.0.range((port.unwrap_or(after), "")..) {
                if port.is_some_and(|p| k.0 > p) {
                    break;
                }
                if include(k.0) {
                    totals.insert(k, v);
                }
                if port.is_none() && totals.len() > page + ProxyType::ALL.len() {
                    break;
                }
            }
        }
        for row in self.proxies.values() {
            if let Some(k) = row.port_key().filter(|k| include(k.0)) {
                totals.entry(k).or_default().mappings += 1;
            }
        }
        for row in self.connections.values() {
            if let Some(k) = row.port_key().filter(|k| include(k.0)) {
                let entry = totals.entry(k).or_default();
                let bytes = row.progress();
                entry.add(bytes.sent_plain, bytes.received_plain);
                entry.active += u64::from(!row.idle_http());
            }
        }
        totals
    }
}

//! Stateless continuation of a live resource membership list. Counters
//! remain live. No pages or credentials are retained between requests.
use super::{index::Selection, Kind, Query, Registry, State};
use anyhow::{ensure, Result};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Default, Serialize)]
pub(super) struct Revisions {
    clients: u64,
    mappings: u64,
    connections: u64,
}

impl Revisions {
    pub(super) fn routes_changed(&mut self) {
        self.mappings = self.mappings.wrapping_add(1);
    }

    pub(super) fn changed(&mut self, kind: Kind) {
        let revision = match kind {
            Kind::Session => &mut self.clients,
            Kind::Proxy(_) => &mut self.mappings,
            Kind::Connection(_) => &mut self.connections,
        };
        *revision = revision.wrapping_add(1);
    }

    fn for_query(&self, q: &Query) -> u64 {
        match q.command.as_str() {
            "clients" => self.clients,
            "proxies" => self.mappings,
            // An existing connection can become withdrawn without closing.
            "connections" if q.withdrawn => self.connections.wrapping_add(self.mappings),
            "connections" => self.connections,
            _ => unreachable!("only live resources support snapshot cursors"),
        }
    }
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub(crate) fn valid_cursor(value: &str) -> bool {
    value.len() == 80 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) struct Sample {
    instance_id: std::sync::Arc<str>,
    revision: u64,
    sampled_at_unix_ms: u64,
    next_cursor: Option<String>,
}

impl Sample {
    pub(super) fn annotate(self, data: &mut Value) {
        data["instance_id"] = self.instance_id.as_ref().into();
        data["revision"] = self.revision.into();
        data["sampled_at_unix_ms"] = self.sampled_at_unix_ms.into();
        data["next_cursor"] = self.next_cursor.into();
        data.as_object_mut().unwrap().remove("next_after");
    }
}

impl State {
    pub(super) fn select_live(&self, registry: &Registry, query: &Query, scope: &str)
        -> Result<(Selection, Sample)>
    {
        let mut q = query.clone();
        let continuation = q.cursor.take();
        q.snapshot = true;
        let revision = registry.revisions.for_query(&q);
        let mut sample = Sample {
            instance_id: self.instance.clone(), revision, sampled_at_unix_ms: now_ms(), next_cursor: None,
        };
        // Bind to the normalized query (including parent ID via scope). The
        // digest detects mismatched cursors, it never grants authorization.
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&(self.instance.as_ref(), revision, scope, &q))?);
        let token = |id: u64| {
            let digest = hash.clone().chain_update(id.to_be_bytes()).finalize();
            format!("{id:016x}{digest:x}")
        };
        if let Some(raw) = continuation {
            ensure!(valid_cursor(&raw), "invalid cursor");
            let id = u64::from_str_radix(&raw[..16], 16)?;
            ensure!(id > q.after && raw == token(id), "stale cursor or changed filters, restart from the first page");
            q.after = id;
        }
        let page = registry.select(&q);
        sample.next_cursor = page.next_after.map(token);
        Ok((page, sample))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::ProxyType;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn membership_changes_invalidate_only_related_domains() {
        let state = State::default();
        let client: Arc<str> = "nas".into();
        let _login = state.session("run", &client);
        let mapping = |i| state.mapping("run", &client, &format!("app-{i}"), Some(6000), ProxyType::Tcp,
            &[], &[], None, "", &Value::Null, None, Value::Null, &Value::Null, "", None);
        let mut guards: Vec<_> = (0..101).map(mapping).collect();
        let mut query = Query { command:"proxies".into(), snapshot:true, ..Default::default() };
        let first = state.snapshot(&query, &Value::Null).unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), 100);
        query.cursor = Some(first["next_cursor"].as_str().unwrap().into());
        let flow = state.typed_connection("run", &client, "app-0", "127.0.0.1:1234".parse().unwrap(),
                                           ProxyType::Tcp, None);
        let status = state.snapshot(&Query { command:"status".into(), ..Default::default() }, &json!({"mode":"frp"})).unwrap();
        assert_eq!(first["instance_id"], status["instance_id"]);
        assert_eq!(status["revisions"]["mappings"], first["revision"]);
        assert_eq!(state.snapshot(&query, &Value::Null).unwrap()["items"][0]["name"], "app-100");
        drop(flow);
        assert!(state.snapshot(&Query { port:Some(6000), ..query.clone() }, &Value::Null).is_err());
        assert!(state.snapshot(&Query { proxy_type:Some("tcp".into()), ..query.clone() }, &Value::Null).is_err());
        let original = guards.pop().unwrap();
        drop(original);
        guards.push(mapping(100));
        assert!(state.snapshot(&query, &Value::Null).is_err());
        assert_eq!(state.snapshot(&Query { command:"proxies".into(), after:101, ..Default::default() },
                                    &Value::Null).unwrap()["items"][0]["name"], "app-100");
    }

    #[test]
    fn withdrawn_cursor_expires_if_a_second_mapping_is_withdrawn() {
        let state = State::default();
        let client: Arc<str> = "nas".into();
        let register = |name| state.mapping("run", &client, name, Some(6000), ProxyType::Tcp, &[], &[],
            None, "", &Value::Null, None, Value::Null, &Value::Null, "", None);
        let make_flow = |name| state.typed_connection("run", &client, name, "127.0.0.1:1234".parse().unwrap(),
                                                     ProxyType::Tcp, None);
        let first = register("first");
        let second = register("second");
        let _second_flow = make_flow("second");
        let _flows: Vec<_> = (0..101).map(|_| make_flow("first")).collect();
        drop(first);
        let mut query = Query { command:"connections".into(), snapshot:true, withdrawn:true, ..Default::default() };
        let page = state.snapshot(&query, &Value::Null).unwrap();
        query.cursor = Some(page["next_cursor"].as_str().unwrap().into());
        assert_eq!(state.snapshot(&query, &Value::Null).unwrap()["items"].as_array().unwrap().len(), 1);
        drop(second);
        assert!(state.snapshot(&query, &Value::Null).is_err());
    }
}

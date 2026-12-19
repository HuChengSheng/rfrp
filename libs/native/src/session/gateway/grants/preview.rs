//! Canonical, process-local grant previews. Never expose a raw hash of a
//! verifier, or hold a candidate configuration between CLI invocations.
use super::{same_credentials, Grant, Policy};
use anyhow::{ensure, Result};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use std::collections::BTreeSet;
use std::sync::Arc;

const MAX_ROWS: usize = 100;
const MAX_PORTS: usize = 4096;
type Signature = Hmac<Sha256>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Change {
    name: String,
    action: &'static str,
    added_ports: Vec<u16>,
    removed_ports: Vec<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    suspended_ports: Vec<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resumed_ports: Vec<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_renewal: Option<bool>,
    credentials_changed: bool,
    pub(super) retire_session: bool,
}

pub(super) struct Plan {
    pub(super) added: usize,
    pub(super) removed: usize,
    pub(super) changed: usize,
    pub(super) truncated: bool,
    pub(super) rows: Vec<Change>,
    signature: Signature,
}

fn field(mac: &mut Signature, bytes: &[u8]) {
    mac.update(&(bytes.len() as u64).to_be_bytes());
    mac.update(bytes);
}

fn sign_grant(mac: &mut Signature, grant: &Grant) {
    field(mac, grant.name.as_bytes());
    if let Some(v) = &grant.verifier {
        mac.update(b"S");
        mac.update(&v.iterations.to_be_bytes());
        field(mac, &v.salt);
        mac.update(&v.stored_key);
        mac.update(&v.server_key);
    } else {
        mac.update(b"T");
        field(mac, grant.fingerprint.as_deref().unwrap_or_default().as_bytes());
        field(mac, grant.previous_fingerprint.as_deref().unwrap_or_default().as_bytes());
        field(mac, grant.renewal_der.as_deref().unwrap_or_default().as_bytes());
    }
    mac.update(&(grant.ports.len() as u64).to_be_bytes());
    for port in &grant.ports {
        mac.update(&port.to_be_bytes());
    }
}

fn difference(left: &[u16], right: &[u16], limit: usize) -> Vec<u16> {
    left.iter().copied().filter(|p| right.binary_search(p).is_err()).take(limit + 1).collect()
}

impl Plan {
    // Sorting, hashing the full candidate and computing port differences are
    // done in the blocking reader, before acquiring the session registry.
    pub(super) fn new(old: &Policy, next: &Policy, key: &[u8; 32], details: bool) -> Self {
        let mut signature = Signature::new_from_slice(key).expect("32-byte HMAC key");
        signature.update(b"rfrp/native-grants/v1");
        signature.update(&(next.by_name.len() as u64).to_be_bytes());
        let mut plan = Self {
            added: 0, removed: 0, changed: 0, truncated: false, rows: Vec::new(), signature,
        };
        let names: BTreeSet<_> = old.by_name.keys().chain(next.by_name.keys()).collect();
        let mut remaining = MAX_PORTS;
        for name in names {
            let before = old.by_name.get(name);
            let after = next.by_name.get(name);
            if let Some(g) = after {
                sign_grant(&mut plan.signature, g);
            }
            let (action, credentials_changed) = match (before, after) {
                (None, Some(_)) => { plan.added += 1; ("added", false) }
                (Some(_), None) => { plan.removed += 1; ("removed", false) }
                (Some(a), Some(b)) if !Arc::ptr_eq(a, b) => {
                    plan.changed += 1;
                    ("changed", !same_credentials(a, b))
                }
                _ => continue,
            };
            if !details || plan.truncated { continue; }
            if plan.rows.len() == MAX_ROWS {
                plan.truncated = true;
                continue;
            }
            let old_ports = before.map_or(&[][..], |g| g.ports.as_slice());
            let new_ports = after.map_or(&[][..], |g| g.ports.as_slice());
            let added_ports = difference(new_ports, old_ports, remaining);
            let removed_ports = difference(old_ports, new_ports, remaining.saturating_sub(added_ports.len()));
            let size = added_ports.len() + removed_ports.len();
            if size > remaining {
                plan.truncated = true;
                continue;
            }
            remaining -= size;
            plan.rows.push(Change {
                device_renewal: (before.is_some_and(|g| g.renewal_der.is_some())
                    || after.is_some_and(|g| g.renewal_der.is_some())).then_some(
                        after.is_some_and(|g| g.renewal_der.is_some())),
                suspended_ports: Vec::new(), resumed_ports: Vec::new(),
                name: name.clone(), action, added_ports, removed_ports, credentials_changed, retire_session: false,
            });
        }
        plan
    }

    pub(super) fn ports(&mut self, updates: &[super::ports::Change]) {
        self.signature.update(&(updates.len() as u64).to_be_bytes());
        for update in updates {
            field(&mut self.signature, update.name.as_bytes());
            field(&mut self.signature, update.run.as_bytes());
            self.signature.update(&(update.suspended_count as u64).to_be_bytes());
            self.signature.update(&(update.bindings.len() as u64).to_be_bytes());
            for (port, kind, name) in &update.bindings {
                self.signature.update(&port.to_be_bytes());
                field(&mut self.signature, kind.name().as_bytes());
                field(&mut self.signature, name.as_bytes());
            }
            for ports in [&update.suspended, &update.resumed] {
                self.signature.update(&(ports.len() as u64).to_be_bytes());
                for port in ports { self.signature.update(&port.to_be_bytes()); }
            }
            if let Ok(i) = self.rows.binary_search_by(|row| row.name.cmp(&update.name)) {
                self.rows[i].suspended_ports.clone_from(&update.suspended);
                self.rows[i].resumed_ports.clone_from(&update.resumed);
            }
        }
    }

    // The registry is locked from the impact check until policy publication.
    // Only affected control runs participate. Ordinary visitor churn and
    // unrelated devices should not invalidate a pending operation.
    pub(super) fn finish(
        mut self, revision: u64, affected: &mut [(&str, &str)], expected: Option<&str>,
    ) -> Result<(String, Vec<Change>)> {
        affected.sort_unstable();
        self.signature.update(&revision.to_be_bytes());
        self.signature.update(&(affected.len() as u64).to_be_bytes());
        for &(name, run) in affected.iter() {
            field(&mut self.signature, name.as_bytes());
            field(&mut self.signature, run.as_bytes());
            if let Ok(i) = self.rows.binary_search_by(|row| row.name.as_str().cmp(name)) {
                self.rows[i].retire_session = true;
            }
        }
        let id = if let Some(id) = expected {
            let mut bytes = [0; 32];
            ensure!(id.len() == 64 && !id.bytes().any(|b| b.is_ascii_uppercase())
                && hex::decode_to_slice(id, &mut bytes).is_ok(), "invalid grant preview ID");
            ensure!(self.signature.verify_slice(&bytes).is_ok(),
                    "grant preview no longer matches. Run 'rfrps reload grants --dry-run' again");
            id.to_owned()
        } else {
            hex::encode(self.signature.finalize().into_bytes())
        };
        Ok((id, self.rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn grant(name: &str, ports: Vec<u16>) -> Grant {
        serde_json::from_value(json!({"name":name, "ports":ports})).unwrap()
    }

    #[test]
    fn omitted_devices_and_ports_are_still_bound_to_the_preview() {
        let old = Policy::default();
        let build = |last_port| {
            let devices = (0..=MAX_ROWS).rev().map(|i| {
                let port = if i == MAX_ROWS { last_port } else { 6000 };
                grant(&format!("node-{i:03}"), vec![port])
            }).collect();
            Policy::new(devices, Some(&old))
        };
        let key = [1; 32];
        let next = build(6001);
        let plan = Plan::new(&old, &next, &key, true);
        assert_eq!(plan.added, MAX_ROWS + 1);
        assert!(plan.truncated);
        let (id, rows) = plan.finish(1, &mut [], None).unwrap();
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows[0].name, "node-000");
        assert_eq!(rows.last().unwrap().name, "node-099");
        let changed = Plan::new(&old, &build(6002), &key, false);
        assert!(changed.finish(1, &mut [], Some(&id)).is_err());

        let large = |n: usize| Policy::new(vec![grant("wide", (1..=n as u16).collect())], None);
        let exact = Plan::new(&old, &large(MAX_PORTS), &key, true);
        assert!(!exact.truncated);
        assert_eq!(exact.rows[0].added_ports.len(), MAX_PORTS);
        let over = Plan::new(&old, &large(MAX_PORTS + 1), &key, true);
        assert!(over.truncated && over.rows.is_empty());
        let (id, _) = over.finish(1, &mut [], None).unwrap();
        assert!(Plan::new(&old, &large(MAX_PORTS + 2), &key, false)
            .finish(1, &mut [], Some(&id)).is_err());
    }

    #[test]
    fn canonical_order_and_instance_scope() {
        let old = Policy::default();
        let a = Policy::new(vec![grant("乙", vec![22]), grant("a", vec![44])], None);
        let b = Policy::new(vec![grant("a", vec![44]), grant("乙", vec![22])], None);
        let key = [3; 32];
        let (id, _) = Plan::new(&old, &a, &key, true)
            .finish(1, &mut [("乙", "1"), ("a", "2")], None).unwrap();
        assert!(Plan::new(&old, &b, &key, false)
            .finish(1, &mut [("a", "2"), ("乙", "1")], Some(&id)).is_ok());
        assert!(Plan::new(&old, &b, &[4; 32], false)
            .finish(1, &mut [("a", "2"), ("乙", "1")], Some(&id)).is_err());
    }
}

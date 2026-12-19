//! Reload the rules behind existing sockets. Building a candidate never
//! registers a provider, starts a probe or touches the live dispatch table.
use super::{sites, Generation, Hub, Rule};
use crate::config::reload::restart_because;
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use zeroize::Zeroizing;

impl Rule {
    fn key(&self) -> (u16, &str, &str, Option<u16>) {
        (self.port, &self.host, &self.path, self.connect_port)
    }
}

fn indexed(rules: &[Rule]) -> BTreeMap<(u16, &str, &str, Option<u16>), &Rule> {
    rules.iter().map(|r| (r.key(), r)).collect()
}

pub(crate) struct Plan {
    revision: u64,
    next: Option<Arc<Generation>>,
    tls: Option<sites::RouteEdit>,
    id: String,
    data: Value,
}

impl Hub {
    pub(crate) fn summary(&self) -> (u64, usize) {
        let current = self.current.read().unwrap();
        (current.revision, current.rules.len())
    }

    /// Validate socket ownership while the original configuration and its
    /// fragments are still available for error locations.
    pub(crate) fn reload_field(&self, rules: &[Rule]) -> Result<Option<String>> {
        let previous = self.generation();
        let old = indexed(&previous.rules);
        let mut changed = None;
        let mut ports = BTreeSet::new();
        for (i, rule) in rules.iter().enumerate() {
            ports.insert(rule.port);
            let Some(active) = previous.ports.get(&rule.port) else {
                return Err(restart_because(format!("routes[{i}].port"),
                    "This route would open a new shared listener. Only routes on existing listeners can be reloaded"));
            };
            if active.mode != rule.mode() {
                let key = match (active.mode, rule.mode()) {
                    (super::Mode::Passthrough, super::Mode::Terminate)
                    | (super::Mode::Connect, super::Mode::SecureConnect)
                    | (super::Mode::Terminate, super::Mode::Passthrough)
                    | (super::Mode::SecureConnect, super::Mode::Connect) => "cert_file",
                    _ => "type",
                };
                return Err(restart_because(format!("routes[{i}].{key}"),
                    "The protocol or TLS mode of a shared listener cannot change online"));
            }
            if changed.is_none() && old.get(&rule.key()).copied() != Some(rule) {
                changed = Some(format!("routes[{i}]"));
            }
        }
        if previous.ports.keys().any(|port| !ports.contains(port)) {
            return Err(restart_because("routes",
                "A shared listener would lose its last route. Keep a route on each running listener"));
        }
        Ok(changed.or_else(|| (old.len() != rules.len()).then(|| "routes".to_owned())))
    }

    /// The gateway checks listener ownership in `reload_field` under the
    /// same writer permit, while source locations are still available.
    pub(crate) fn plan(&self, rules: Vec<Rule>, key: &[u8; 32]) -> Result<Plan> {
        let previous = self.generation();
        let revision = previous.revision;
        let tls = self
            .sites
            .as_ref()
            .map(|sites| sites.prepare_routes(&rules))
            .transpose()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC key");
        mac.update(b"rfrp/native-routes/v1");
        mac.update(&revision.to_be_bytes());
        if let Some(update) = &tls {
            mac.update(&update.revision.to_be_bytes());
            for hash in &update.digests {
                mac.update(hash);
            }
        }
        let old = indexed(&previous.rules);
        let new = indexed(&rules);
        let (mut added, mut removed, mut modified) = (0, 0, 0);
        let mut changes = Vec::new();
        for k in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
            let before = old.get(k).copied();
            let after = new.get(k).copied();
            // Include credentials in the keyed comparison, never in output.
            let encoded = Zeroizing::new(serde_json::to_vec(&(before, after))?);
            mac.update(&(encoded.len() as u64).to_be_bytes());
            mac.update(&encoded);
            if before == after {
                continue;
            }
            let (action, rule) = match (before, after) {
                (None, Some(r)) => {
                    added += 1;
                    ("add", r)
                }
                (Some(r), None) => {
                    removed += 1;
                    ("remove", r)
                }
                (Some(_), Some(r)) => {
                    modified += 1;
                    ("modify", r)
                }
                (None, None) => unreachable!(),
            };
            if changes.len() < 64 {
                let members = |r: &Rule| {
                    r.destinations()
                        .enumerate()
                        .map(|(i, d)| {
                            json!({
                                "client":d.client,"service":d.service,"weight":r.weight(i)
                            })
                        })
                        .collect::<Vec<_>>()
                };
                let mut change = json!({
                    "action":action,"type":rule.kind,"port":rule.port,"host":rule.host,
                    "path":rule.path,"connectPort":rule.connect_port,"balance":rule.strategy(),
                    "members":members(rule),"health":rule.health,"healthPath":rule.health_path,
                    "authentication":rule.basic_auth.is_some(),
                    "authenticationChanged":before.and_then(|r|r.basic_auth.as_ref())!=after.and_then(|r|r.basic_auth.as_ref())
                });
                if let (Some(prior), Some(_)) = (before, after) {
                    change["previous"] = json!({
                        "balance":prior.strategy(),"members":members(prior),
                        "health":prior.health,"healthPath":prior.health_path,
                        "authentication":prior.basic_auth.is_some()
                    });
                }
                changes.push(change);
            }
        }
        let changed = added + removed + modified != 0;
        let data = json!({"scope":"routes","revision":revision,"changed":changed,
            "previous":previous.rules.len(),"rules":rules.len(),"added":added,"removed":removed,"modified":modified,
            "changesTruncated":changes.len()<added+removed+modified,"changes":changes});
        let next = if changed {
            let number = revision.checked_add(1).context("route revision overflow")?;
            Some(Arc::new(Generation::build(rules, Some(&previous), number)))
        } else {
            None
        };
        Ok(Plan {
            revision,
            next,
            tls,
            id: hex::encode(mac.finalize().into_bytes()),
            data,
        })
    }

    pub(crate) fn apply(
        &self,
        mut plan: Plan,
        preview: bool,
        expected: Option<&str>,
    ) -> Result<Value> {
        ensure!(
            expected.is_none_or(|id| id == plan.id),
            "route preview changed. Run 'rfrps reload routes --dry-run' again"
        );
        if preview {
            plan.data["dryRun"] = true.into();
            plan.data["previewId"] = plan.id.into();
            return Ok(plan.data);
        }
        if let Some(id) = expected {
            plan.data["appliedPreviewId"] = id.into();
        }
        if let Some(next) = plan.next {
            let mut current = self.current.write().unwrap();
            ensure!(
                current.revision == plan.revision,
                "route table changed during validation"
            );
            let revision = next.revision;
            // Release the previous generation's maps and slots outside the
            // read-side lock, even if no request currently references them.
            let retired = current.clone();
            let publish = || {
                *current = next;
            };
            if let (Some(sites), Some(edit)) = (&self.sites, plan.tls) {
                sites.publish_routes(edit, publish);
            } else {
                publish();
            }
            drop(current);
            self.changed.send_replace(revision);
            drop(retired);
            plan.data["revision"] = revision.into();
        }
        Ok(plan.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServiceKind;

    fn rule(host: &str, name: &str) -> Rule {
        serde_json::from_value(json!({"type":"http","port":8080,"host":host,
            "service":name,"client":"test","health_path":"/ready","health":{}}))
        .unwrap()
    }

    #[test]
    fn reordered_rules_preserve_revision_and_membership_checks() -> Result<()> {
        let a = rule("one.test", "alpha");
        let b = rule("two.test", "beta");
        let hub = Hub::new(&[a.clone(), b.clone()])?;
        let before = hub.generation();
        let plan = hub.plan(vec![b.clone(), a.clone()], &[1; 32])?;
        assert_eq!(hub.apply(plan, false, None)?["changed"], false);
        assert!(Arc::ptr_eq(&before, &hub.generation()));
        let mut changed = a.clone();
        changed.health_path = Some("/other".into());
        let plan = hub.plan(vec![b, changed], &[1; 32])?;
        hub.apply(plan, false, None)?;
        let after = hub.generation();
        let check = |g: &Generation, name: &str| {
            g.ports[&8080].lookup(name, "/").unwrap().members[0]
                .healthy
                .clone()
                .unwrap()
        };
        assert!(Arc::ptr_eq(
            &check(&before, "two.test"),
            &check(&after, "two.test")
        ));
        assert!(!Arc::ptr_eq(
            &check(&before, "one.test"),
            &check(&after, "one.test")
        ));
        Ok(())
    }

    #[test]
    fn preview_authenticates_changes_beyond_the_display_limit() -> Result<()> {
        let hub = Hub::new(&[rule("old.test", "alpha")])?;
        let mut rules: Vec<_> = (0..65)
            .map(|i| rule(&format!("host-{i:02}.test"), "alpha"))
            .collect();
        let plan = hub.plan(rules.clone(), &[8; 32])?;
        assert_eq!(plan.data["changesTruncated"], true);
        assert_eq!(plan.data["changes"].as_array().unwrap().len(), 64);
        rules[64].weight = 7;
        let different = hub.plan(rules, &[8; 32])?;
        assert!(hub.apply(different, false, Some(&plan.id)).is_err());
        assert_eq!(hub.summary(), (1, 1));
        Ok(())
    }

    #[test]
    fn detached_registration_is_reused_only_by_its_original_destination() -> Result<()> {
        let initial = rule("one.test", "alpha");
        let hub = Hub::new(std::slice::from_ref(&initial))?;
        let mut original = hub.subscribe("test", "alpha", 8080, ServiceKind::Http)?;
        original.publish();
        let removed = hub.plan(vec![rule("one.test", "beta")], &[1; 32])?;
        hub.apply(removed, false, None)?;
        assert!(original.status.hosts().is_empty());
        assert!(hub
            .subscribe("test", "alpha", 8080, ServiceKind::Http)
            .is_err());
        let restored = hub.plan(vec![initial], &[1; 32])?;
        hub.apply(restored, false, None)?;
        assert_eq!(original.status.hosts(), ["one.test"]);
        assert!(hub
            .subscribe("test", "alpha", 8080, ServiceKind::Http)
            .is_err());
        drop(original);
        assert!(hub
            .subscribe("test", "alpha", 8080, ServiceKind::Http)
            .is_ok());
        Ok(())
    }
}

//! Explicit rules and their runtime signals are published under the same lock.
//! Only the gateway reload writer may change a revision.
use super::*;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

#[derive(PartialEq, Eq, Serialize)]
struct Access {
    direct: bool,
    allow: BTreeSet<String>,
}

#[derive(PartialEq, Eq)]
pub(in crate::session::gateway) struct Rules(BTreeMap<Target, Access>);

impl Rules {
    pub(in crate::session::gateway) fn new(rules: &[Rule]) -> Self {
        Self(
            rules
                .iter()
                .map(|r| {
                    (
                        Target {
                            provider: r.provider.clone(),
                            service: r.service.clone(),
                            protocol: r.protocol,
                        },
                        Access {
                            direct: r.direct,
                            allow: r.allow.iter().cloned().collect(),
                        },
                    )
                })
                .collect(),
        )
    }

    pub(super) fn authorized(&self, target: &Target, visitor: &str) -> Option<bool> {
        self.0
            .get(target)
            .filter(|rule| rule.allow.contains(visitor))
            .map(|rule| rule.direct)
    }

    pub(super) fn contains(&self, target: &Target) -> bool {
        self.0.contains_key(target)
    }
}

pub(in crate::session::gateway) struct Plan {
    revision: u64,
    changed: bool,
    next: Arc<Rules>,
    id: String,
    result: Value,
}

impl Plan {
    pub(in crate::session::gateway) fn new(
        revision: u64,
        old: &Rules,
        next: Rules,
        key: &[u8; 32],
    ) -> Result<Self> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC key");
        mac.update(b"rfrp/private-rules/v1");
        mac.update(&revision.to_be_bytes());
        let mut changes = Vec::new();
        let (mut added, mut removed, mut modified) = (0, 0, 0);
        for target in old.0.keys().chain(next.0.keys()).collect::<BTreeSet<_>>() {
            let before = old.0.get(target);
            let after = next.0.get(target);
            mac.update(&serde_json::to_vec(&(target, before, after))?);
            if before == after {
                continue;
            }
            let action = match (before, after) {
                (None, _) => {
                    added += 1;
                    "add"
                }
                (_, None) => {
                    removed += 1;
                    "remove"
                }
                _ => {
                    modified += 1;
                    "modify"
                }
            };
            // Bound the local response while authenticating every rule above.
            if changes.len() < 64 {
                let empty = BTreeSet::new();
                let from = before.map_or(&empty, |a| &a.allow);
                let to = after.map_or(&empty, |a| &a.allow);
                changes.push(json!({
                    "action":action,"provider":target.provider,"service":target.service,"type":target.protocol,
                    "allow":to.difference(from).collect::<Vec<_>>(),
                    "revoke":from.difference(to).collect::<Vec<_>>(),
                    "previousDirect":before.map(|a|a.direct),"direct":after.map(|a|a.direct),
                }));
            }
        }
        let changed = added + removed + modified != 0;
        let result = json!({"scope":"private", "revision":revision,"previous":old.0.len(),"rules":next.0.len(),
            "added":added,"removed":removed,"modified":modified,"changed":changed,
            "changesTruncated":changes.len()<added+removed+modified,"changes":changes});
        Ok(Self {
            revision,
            changed,
            next: Arc::new(next),
            id: hex::encode(mac.finalize().into_bytes()),
            result,
        })
    }
}

impl Directory {
    pub(in crate::session::gateway) fn snapshot(&self) -> (u64, Arc<Rules>) {
        let state = self.state.lock().unwrap();
        (state.revision, state.rules.clone())
    }

    pub(in crate::session::gateway) fn summary(&self) -> (u64, usize) {
        let state = self.state.lock().unwrap();
        (state.revision, state.rules.0.len())
    }

    pub(in crate::session::gateway) async fn apply(
        &self,
        mut plan: Plan,
        preview: bool,
        expected: Option<&str>,
    ) -> Result<Value> {
        ensure!(
            expected.is_none_or(|id| id == plan.id),
            "private preview changed. Run 'rfrps reload private --dry-run' again"
        );
        let mut retiring = Vec::new();
        let mut affected = 0usize;
        {
            let mut state = self.state.lock().unwrap();
            ensure!(
                plan.revision == state.revision,
                "private policy changed during validation"
            );
            let publish = !preview && plan.changed;
            let revision = if publish {
                state
                    .revision
                    .checked_add(1)
                    .context("private revision overflow")?
            } else {
                state.revision
            };
            for (target, visitors) in &mut state.active {
                visitors.retain(|owner, permission| {
                    let allowed = plan.next.authorized(target, owner);
                    let signal = match allowed {
                        None => Some(&permission.access),
                        Some(false) => permission.direct.as_ref(),
                        Some(true) => None,
                    };
                    if let Some(signal) = signal {
                        let count = signal.receiver_count();
                        affected += count;
                        if publish {
                            signal.send_replace(true);
                            if signal.receiver_count() > 0 {
                                retiring.push(signal.clone());
                            }
                        }
                    }
                    if publish && allowed == Some(false) {
                        permission.direct = None;
                    }
                    !publish || allowed.is_some()
                });
            }
            if publish {
                state.active.retain(|_, visitors| !visitors.is_empty());
                state.slots.retain(|_, slot| slot.strong_count() != 0);
                state.revision = revision;
                state.rules = plan.next;
            }
            plan.result["revision"] = revision.into();
        }
        plan.result["affectedConnections"] = affected.into();
        if preview {
            plan.result["dryRun"] = true.into();
            plan.result["previewId"] = plan.id.into();
        } else {
            if expected.is_some() {
                plan.result["appliedPreviewId"] = plan.id.into();
            }
            timeout(Duration::from_secs(5), async {
                for signal in retiring {
                    signal.closed().await;
                }
            })
            .await
            .context(
                "private rules applied but cleanup timed out. Inspect rfrps info -j and rfrps conn",
            )?;
        }
        Ok(plan.result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, allow: &[&str]) -> Rule {
        Rule {
            provider: "office".into(),
            service: name.into(),
            protocol: crate::private::Protocol::Tcp,
            direct: false,
            allow: allow.iter().map(|v| v.to_string()).collect(),
        }
    }

    fn plan(dir: &Directory, rules: &[Rule]) -> Plan {
        let (revision, old) = dir.snapshot();
        Plan::new(revision, &old, Rules::new(rules), &[0; 32]).unwrap()
    }

    #[tokio::test]
    async fn revoke_waits_for_active_work_and_never_revives_queued_requests() {
        let initial = [rule("shell", &["alice", "bob"])];
        let dir = Directory::new(&initial, None);
        let target = Target {
            provider: "office".into(),
            service: "shell".into(),
            protocol: crate::private::Protocol::Tcp,
        };
        let (old, other) = {
            let mut state = dir.state.lock().unwrap();
            let users = state.active.entry(target).or_default();
            let a = Arc::downgrade(&users.entry("alice".into()).or_default().access);
            let b = Arc::downgrade(&users.entry("bob".into()).or_default().access);
            (a, b)
        };
        let active = activate(&old).unwrap();
        let survivor = activate(&other).unwrap();
        let removed = [rule("shell", &["bob"])];
        let preview = dir.apply(plan(&dir, &removed), true, None).await.unwrap();
        assert_eq!(preview["affectedConnections"], 1);
        assert!(!active.has_changed().unwrap());
        let task = dir.apply(plan(&dir, &removed), false, preview["previewId"].as_str());
        tokio::pin!(task);
        assert!(futures::poll!(&mut task).is_pending());
        assert!(*active.borrow());
        assert!(activate(&old).is_err());
        drop(active);
        assert_eq!(task.await.unwrap()["revision"], 2);
        dir.apply(plan(&dir, &initial), false, None).await.unwrap();
        assert!(activate(&old).is_err());
        assert!(!survivor.has_changed().unwrap());
        assert!(dir
            .apply(plan(&dir, &removed), false, preview["previewId"].as_str())
            .await
            .is_err());
    }

    #[test]
    fn preview_covers_unlisted_changes_and_ignores_order() {
        let dir = Directory::new(&[], None);
        let mut many: Vec<_> = (0..65)
            .map(|i| rule(&format!("svc-{i:02}"), &["alice", "bob"]))
            .collect();
        let initial = plan(&dir, &many);
        assert_eq!(initial.result["changesTruncated"], true);
        assert_eq!(initial.result["changes"].as_array().unwrap().len(), 64);
        many.reverse();
        many[0].allow.reverse();
        assert_eq!(plan(&dir, &many).id, initial.id);
        many[0].allow.pop();
        assert_ne!(plan(&dir, &many).id, initial.id);
    }
}

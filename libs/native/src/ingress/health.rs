//! Each membership gets an independent timer. Only probes in flight consume
//! global capacity, and an old channel's result never applies to its successor.
use super::{current, http, Field, Rule, Sender, Stream, Table};
use anyhow::Result;
use serde::Deserialize;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, Notify, Semaphore},
    task::JoinSet,
    time::timeout,
};

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Policy {
    interval_secs: u64,
    timeout_ms: u64,
    failures: u16,
    successes: u16,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            interval_secs: 5,
            timeout_ms: 3000,
            failures: 2,
            successes: 1,
        }
    }
}

impl Policy {
    // Preserve the established health_path-only behavior.
    pub(super) fn http() -> Self {
        Self {
            failures: 1,
            ..Default::default()
        }
    }

    pub(super) fn validate(&self, rule: &Rule, index: usize) -> Result<()> {
        let invalid = |key: &str, reason: &'static str| {
            anyhow::anyhow!(reason).context(Field(format!("routes[{index}].health{key}")))
        };
        if !rule.kind.is_tcp() && rule.health_path.is_none() {
            return Err(invalid(
                "",
                "use health on a TCP pool, or set health_path for an HTTP route",
            ));
        }
        if !(1..=3600).contains(&self.interval_secs) {
            return Err(invalid(
                ".interval_secs",
                "use 1 to 3600 seconds between checks",
            ));
        }
        if !(100..=10000).contains(&self.timeout_ms) {
            return Err(invalid(
                ".timeout_ms",
                "use a probe timeout from 100 to 10000 milliseconds",
            ));
        }
        if !(1..=100).contains(&self.failures) || !(1..=100).contains(&self.successes) {
            return Err(invalid(
                "",
                "set failures and successes to integers from 1 to 100",
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Check {
    sample: Mutex<Option<Sample>>,
    pub(super) changed: Notify,
}

struct Sample {
    owner: mpsc::WeakSender<super::Job>,
    state: Option<bool>,
    streak: i16,
}

impl Check {
    pub(super) fn status(&self, tx: &Sender) -> Option<bool> {
        let guard = self.sample.lock().unwrap();
        let sample = guard.as_ref()?;
        if sample.owner.upgrade()?.same_channel(tx) {
            sample.state
        } else {
            None
        }
    }
    fn observe(&self, tx: &Sender, success: bool, policy: &Policy) {
        let mut guard = self.sample.lock().unwrap();
        if !guard.as_ref().is_some_and(|s| {
            s.owner
                .upgrade()
                .is_some_and(|owner| owner.same_channel(tx))
        }) {
            *guard = Some(Sample {
                owner: tx.downgrade(),
                state: None,
                streak: 0,
            });
        }
        let sample = guard.as_mut().unwrap();
        if success {
            sample.streak = sample.streak.max(0).saturating_add(1);
            if sample.streak >= policy.successes as i16 {
                sample.state = Some(true);
            }
        } else {
            sample.streak = sample.streak.min(0).saturating_sub(1);
            if -i32::from(sample.streak) >= i32::from(policy.failures) {
                sample.state = Some(false);
            }
        }
    }
}

async fn probe(tx: &Sender, host: &str, path: Option<&str>, timeout_ms: u64) -> bool {
    if let Some(path) = path {
        return http::probe(tx, host, path).await.unwrap_or(false);
    }
    let (reply, answer) = oneshot::channel();
    if tx
        .try_send((
            Stream::TcpProbe { reply, timeout_ms },
            SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
        ))
        .is_err()
    {
        return false;
    }
    answer.await.unwrap_or(false)
}

pub(super) fn spawn(router: &Table, tasks: &mut JoinSet<Result<()>>, limit: &Arc<Semaphore>) {
    for (host, paths) in &router.hosts {
        for (_, group) in paths {
            let Some(policy) = &group.health else {
                continue;
            };
            for member in &group.members {
                let Some(check) = member.healthy.clone() else {
                    continue;
                };
                let (slot, policy, limit) = (member.slot.clone(), policy.clone(), limit.clone());
                let (host, path) = (host.clone(), group.health_path.clone());
                // Reload can create a check for a registration already online.
                check.changed.notify_one();
                tasks.spawn(async move {
                    loop {
                        check.changed.notified().await;
                        loop {
                            let Some(tx)=current(&slot) else {break};
                            let permit = tokio::select! {
                                _ = tx.closed() => break,
                                permit = limit.acquire() => permit?,
                            };
                            let ok=tokio::select! {
                                _=tx.closed()=>break,
                                result=timeout(Duration::from_millis(policy.timeout_ms),probe(&tx,&host,path.as_deref(),policy.timeout_ms))=>result.unwrap_or(false)
                            };
                            drop(permit);
                            check.observe(&tx,ok,&policy);
                            if !ok && check.status(&tx) == Some(false) {
                                let retired = {
                                    let mut entry = slot.lock().unwrap();
                                    if entry.active.as_ref().is_some_and(|s| s.same_channel(&tx)) {
                                        entry.http_pool.as_mut().map(std::mem::take)
                                    } else { None }
                                };
                                drop(retired);
                            }
                            tokio::select! {
                                _=tx.closed()=>break,
                                _=tokio::time::sleep(Duration::from_secs(policy.interval_secs))=>{}
                            }
                        }
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn timeout_or_rule_task_shutdown_cancels_the_queued_http_probe() {
        for expired in [true, false] {
            let (tx, mut rx) = mpsc::channel(1);
            let mut tasks = JoinSet::new();
            tasks.spawn(async move {
                timeout(
                    Duration::from_millis(100),
                    probe(&tx, "test.example", Some("/ready"), 100),
                )
                .await
            });
            let (
                Stream::Http {
                    socket: _work,
                    cancel,
                    probe: true,
                    ..
                },
                _,
                load,
            ) = rx.recv().await.unwrap()
            else {
                panic!("expected an HTTP probe");
            };
            assert!(load.is_none() && !cancel.is_cancelled());
            if expired {
                tokio::time::advance(Duration::from_millis(101)).await;
                assert!(tasks.join_next().await.unwrap().unwrap().is_err());
            } else {
                tasks.shutdown().await;
            }
            assert!(cancel.is_cancelled());
        }
    }

    #[test]
    fn thresholds_are_consecutive_and_scoped_to_registration() {
        let check = Check::default();
        let policy = Policy {
            failures: 2,
            successes: 2,
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel(1);
        for (ok, state) in [
            (true, None),
            (true, Some(true)),
            (false, Some(true)),
            (true, Some(true)),
            (false, Some(true)),
            (false, Some(false)),
            (true, Some(false)),
            (true, Some(true)),
        ] {
            check.observe(&tx, ok, &policy);
            assert_eq!(check.status(&tx), state);
        }
        let (new, _rx) = mpsc::channel(1);
        assert_eq!(check.status(&new), None);
        check.observe(&new, true, &policy);
        assert_eq!(check.status(&new), None);
        assert_eq!(check.status(&tx), None);
    }
}

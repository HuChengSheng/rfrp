//! Pull the gateway's latest decisions only on an explicit request. A child
//! stream can be cancelled or refused without losing the control session.
use super::{AgentStatus, State};
use crate::ingress::HealthCounts;
use crate::session::{recv, send, Message, VERSION};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

impl HealthCounts {
    fn summary(&self) -> &'static str {
        match (self.healthy, self.unhealthy, self.pending, self.unchecked) {
            (0, 0, 0, 0) => "unrouted",
            (_, 0, 0, 0) => "healthy",
            (0, _, 0, 0) => "unhealthy",
            (0, 0, _, 0) => "pending",
            (0, 0, 0, _) => "unchecked",
            _ => "mixed",
        }
    }
}

impl AgentStatus {
    /// Add per-service routing decisions without probing the backend. A down
    /// gateway or an unsupported query must not imply an unhealthy service.
    pub async fn health(&self) -> Value {
        let result = tokio::time::timeout(Duration::from_secs(2), self.query_health()).await;
        match result {
            Ok(Some(snapshot)) => snapshot,
            _ => {
                let mut snapshot = self.snapshot();
                annotate(&mut snapshot, None);
                snapshot
            }
        }
    }

    async fn query_health(&self) -> Option<Value> {
        let _guard = self.0.health_query.lock().await;
        if self.is_draining() { return None; }
        let state = self.0.state.lock().unwrap().clone();
        let session = state.live.as_ref()?;
        if !state
            .targets
            .routes
            .iter()
            .any(|service| service.kind.is_tcp() || service.kind.routed())
        {
            return None;
        }
        let agent = state.agent.upgrade()?;
        let mut wire = agent.dial().await.ok()?;
        drop(agent);
        send(
            &mut wire,
            &Message::RouteHealth {
                version: VERSION,
                run: session.run.clone(),
            },
        )
        .await
        .ok()?;
        let Message::RouteHealthResult {
            routes_revision,
            service_revision,
            rows,
        } = recv(&mut wire).await.ok()?
        else {
            return None;
        };
        let current = self.0.state.lock().unwrap().clone();
        if !same_session(&state, &current)
            || service_revision != current.service_revision
            || rows.len() != current.targets.routes.len()
            || routes_revision == 0
        {
            return None;
        }
        let mut snapshot = self.render(&current);
        snapshot["routes_revision"] = routes_revision.into();
        annotate(&mut snapshot, Some(&rows));
        Some(snapshot)
    }
}

fn same_session(before: &State, now: &State) -> bool {
    before.targets.revision == now.targets.revision
        && before.ports_revision == now.ports_revision
        && before
            .live
            .as_ref()
            .zip(now.live.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
}

fn annotate(snapshot: &mut Value, rows: Option<&[Option<HealthCounts>]>) {
    let online = snapshot["phase"] == "online";
    if let Some(services) = snapshot["services"].as_array_mut() {
        for (index, service) in services.iter_mut().enumerate() {
            let data = rows.and_then(|items| items.get(index));
            let status = if !online {
                "offline"
            } else if service["status"] == "suspended" {
                "suspended"
            } else if !matches!(
                service["type"].as_str(),
                Some("tcp" | "http" | "https" | "tcpmux")
            ) {
                "unchecked"
            } else {
                match data {
                    Some(Some(counts)) => counts.summary(),
                    Some(None) => "unchecked",
                    None => "unavailable",
                }
            };
            let mut health = match data {
                Some(Some(counts)) if status != "suspended" && online => json!(counts),
                _ => json!({}),
            };
            health["state"] = status.into();
            service["route_health"] = health;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_reactivation_does_not_reuse_an_earlier_result() {
        use crate::config::ClientConfig;
        let config: ClientConfig = toml::from_str("server='127.0.0.1:7443'").unwrap();
        let status = AgentStatus::new(&config);
        let mut before = status.0.state.lock().unwrap().clone();
        let live = super::super::Session {
            quic: None,
            run: "a".into(),
            since: std::time::Instant::now(),
            certificate: None,
            device_certificate: None,
            pool_target: None,
            pool_limit_revision: None,
            ports: vec![6000],
            reports: false,
            services: vec![Arc::default()],
            traffic: Arc::default(),
            updates: None,
        };
        before.live = Some(Arc::new(live));
        before.active_ports = 1;
        let mut after = before.clone();
        assert!(same_session(&before, &after));
        after.ports_revision += 2;
        assert!(!same_session(&before, &after));
        after = before.clone();
        after.targets.revision += 1;
        assert!(!same_session(&before, &after));
        after.live = None;
        assert!(!same_session(&before, &after));
    }

    #[test]
    fn mixed_verdicts_are_not_reported_as_healthy() {
        let mut counts = HealthCounts::default();
        assert_eq!(counts.summary(), "unrouted");
        counts.unchecked = 1;
        assert_eq!(counts.summary(), "unchecked");
        counts.pending = 1;
        assert_eq!(counts.summary(), "mixed");
        counts.unchecked = 0;
        assert_eq!(counts.summary(), "pending");
        counts.healthy = 2;
        assert_eq!(counts.summary(), "mixed");
        counts.pending = 0;
        assert_eq!(counts.summary(), "healthy");
        counts.unhealthy = 1;
        assert_eq!(counts.summary(), "mixed");
        counts.healthy = 0;
        assert_eq!(counts.summary(), "unhealthy");
    }

    #[test]
    fn missing_reply_cannot_fabricate_a_backend_failure() {
        let mut view = json!({"phase":"online","services":[{"type":"tcp","status":"running"},
            {"type":"udp","status":"running"},{"type":"http","status":"suspended"}]});
        annotate(&mut view, None);
        assert_eq!(view["services"][0]["route_health"]["state"], "unavailable");
        assert_eq!(view["services"][1]["route_health"]["state"], "unchecked");
        assert_eq!(view["services"][2]["route_health"]["state"], "suspended");
        view["phase"] = "reconnecting".into();
        annotate(&mut view, None);
        assert!(view["services"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["route_health"]["state"] == "offline"));
    }
}

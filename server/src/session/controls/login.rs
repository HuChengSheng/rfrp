//! Exercise the actual gateway LoginResp path with deterministic short writes.
use super::Origin;
use crate::{
    session::{run, Link, Services},
    transport::{DirectSession, Ingress, Protocol, Security, Stream},
    Config, TIMEOUT,
};
use frp_wire::{session::{self, First, Format}, v1, websocket::BoxedIo};
use serde_json::{json, Value};
use tokio::{io::duplex, sync::mpsc};
use tokio_util::compat::TokioAsyncReadCompatExt;

async fn first(format: Format) -> First {
    let (a, b) = duplex(8192);
    let mut client = a.compat();
    let mut server = b.compat();
    let mut login = json!({"run_id":"run", "user":"team", "client_id":"edge", "pool_count":0});
    v1::sign_token_message(&mut login, b"").unwrap();
    let mut request = Box::pin(session::client_login(&mut client, format, json!({}), login));
    assert!(futures::poll!(&mut request).is_pending());
    session::first(&mut server).await.unwrap()
}

fn fixture() -> (Config, Services) {
    let cfg = serde_json::from_value(json!({})).unwrap();
    let services = Services::default();
    services.state.enable_dashboard();
    services.state.enable_prometheus();
    (cfg, services)
}

fn snapshot(services: &Services, resource: &str) -> Value {
    services.state.embedded_snapshot(resource, 0, &json!({"mode":"frp"})).unwrap()
}

fn unpublished(services: &Services) {
    let state = &services.state;
    assert_eq!(snapshot(services, "status")["clients"], 0);
    for resource in ["clients", "events", "proxies", "connections"] {
        assert_eq!(snapshot(services, resource)["items"], json!([]));
    }
    assert!(state.web_client("team.edge", None).unwrap().is_none());
    assert!(state.prometheus_text().lines().any(|l| l == "frp_server_client_counts 0"));
}

fn login<'a>(cfg: &'a Config, services: &Services, first: First, socket: tokio::io::DuplexStream)
    -> impl std::future::Future<Output = anyhow::Result<()>> + 'a {
    let (sender, incoming) = mpsc::channel(1);
    let server: BoxedIo = Box::new(socket);
    let direct = DirectSession { sender, security: Security::Plain };
    run((Stream::Right(server.compat()), first), incoming, cfg, services.clone(), Link::Direct(direct),
        "127.0.0.1:17000".parse().unwrap(), Ingress::stream(Protocol::Tcp, Security::Plain, false))
}

#[tokio::test(start_paused = true)]
async fn short_write_or_timeout_never_publishes_a_login_or_routes_old_work() {
    for format in [Format::V1, Format::V2Binary] {
        for expire in [false, true] {
            let (cfg, services) = fixture();
            let (client, socket) = duplex(1);
            let mut attempt = Box::pin(login(&cfg, &services, first(format).await, socket));
            assert!(futures::poll!(&mut attempt).is_pending());
            let mut early = Box::pin(services.direct.route("run", Security::Plain));
            assert!(futures::poll!(&mut early).is_pending());
            unpublished(&services);
            let other = services.controls.acquire("sibling", "other", "edge", None, Origin::Network)
                .await.unwrap();
            drop(other);
            if expire {
                tokio::time::advance(TIMEOUT).await;
            } else {
                drop(client);
            }
            let error = attempt.await.unwrap_err();
            if expire {
                assert!(error.to_string().contains("timed out"));
            } else {
                assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(),
                           std::io::ErrorKind::BrokenPipe);
            }
            unpublished(&services);
            assert!(services.controls.0.lock().unwrap().is_empty());
            assert!(services.direct.route("run", Security::Plain).await.is_err());

            // Resume an old work lookup only after another login used the same ID.
            let (client, socket) = duplex(8192);
            let mut resumed = Box::pin(login(&cfg, &services, first(format).await, socket));
            assert!(futures::poll!(&mut resumed).is_pending());
            let (kind, msg) = format.receive(&mut client.compat()).await.unwrap();
            assert_eq!(kind, b'1');
            assert_eq!(msg["run_id"], "run");
            assert!(early.await.is_err());
            assert!(services.direct.route("run", Security::Plain).await.is_ok());
            assert_eq!(snapshot(&services, "events")["items"].as_array().unwrap().len(), 1);
            drop(resumed);
            assert!(services.controls.0.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn in_flight_reply_finishes_before_handoff_and_latest_session_owns_the_run() {
    for format in [Format::V1, Format::V2Binary] {
        let (cfg, services) = fixture();
        let (client, socket) = duplex(1);
        let mut old = Box::pin(login(&cfg, &services, first(format).await, socket));
        assert!(futures::poll!(&mut old).is_pending());
        let (new_client, socket) = duplex(8192);
        let mut newest = Box::pin(login(&cfg, &services, first(format).await, socket));
        assert!(futures::poll!(&mut newest).is_pending());
        assert!(futures::poll!(&mut old).is_pending());
        unpublished(&services);
        let mut reader = client.compat();
        let (reply, result) = tokio::join!(format.receive(&mut reader), old);
        result.unwrap();
        assert_eq!(reply.unwrap().1["run_id"], "run");
        assert!(futures::poll!(&mut newest).is_pending());
        let mut live = new_client.compat();
        assert_eq!(format.receive(&mut live).await.unwrap().1["run_id"], "run");
        let rows = snapshot(&services, "clients");
        let events = snapshot(&services, "events");
        let events = events["items"].as_array().unwrap();
        assert_eq!(rows["items"].as_array().unwrap().len(), 1);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["event"], "connected");
        assert_eq!(events[0]["resource_id"], rows["items"][0]["id"]);
        assert_eq!(events[1]["disconnect_reason"], "session_replaced");
        assert_eq!(events[1]["resource_id"], events[2]["resource_id"]);
        assert_ne!(events[1]["resource_id"], events[0]["resource_id"]);
        assert!(services.direct.route("run", Security::Plain).await.is_ok());
        assert_eq!(services.state.web_client("team.edge", None).unwrap().unwrap()["online"], true);
        drop(newest);
        assert_eq!(snapshot(&services, "status")["clients"], 0);
        assert!(services.controls.0.lock().unwrap().is_empty());
    }
}

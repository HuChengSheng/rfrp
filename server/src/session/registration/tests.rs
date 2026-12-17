use super::*;

fn events(state: &admin::State) -> Value {
    state.embedded_snapshot("events", 0, &json!({"mode":"frp"})).unwrap()["items"].take()
}

#[tokio::test]
async fn drain_cancels_pending_bind_without_publishing() {
    let cfg = serde_json::from_value(json!({
        "proxyBindAddr":"127.0.0.1", "maxPortsPerClient":1
    })).unwrap();
    let (owner, _stop) = controls::Controls::default()
        .acquire("run", "", "client", None, controls::Origin::Network).await.unwrap();
    let mut proxies = Proxies::for_test(&cfg, &owner);
    let lifecycle = crate::embedded::Lifecycle::default();
    proxies.lifecycle = Some(lifecycle.clone());
    let groups = proxies.groups.clone();
    let _lock = groups.hold_creation().await;
    let names = proxies.names.clone();
    let ports = proxies.port_slots.clone().unwrap();
    let req = json!({"proxy_name":"demo","group":"workers"});
    let mut pending = Box::pin(proxies.register(&req));
    assert!(futures::poll!(&mut pending).is_pending());
    assert_eq!(lifecycle.tasks.len(), 1);
    assert!(names.0.lock().unwrap().contains("demo"));
    assert_eq!(ports.available_permits(), 0);
    lifecycle.draining.cancel();
    let err = pending.now_or_never().expect("drain must not wait on group creation").unwrap_err();
    assert_eq!(err.to_string(), "virtual identity is draining");
    assert!(lifecycle.tasks.is_empty());
    assert!(names.0.lock().unwrap().is_empty());
    assert_eq!(ports.available_permits(), 1);
    assert!(proxies.entries.is_empty());
    assert_eq!(events(&proxies.pool.state), json!([]));
}

#[tokio::test]
async fn cancelled_registration_and_withdrawal_allow_same_port_retry() {
    let cfg = serde_json::from_value(json!({
        "proxyBindAddr":"127.0.0.1","maxPortsPerClient":1
    })).unwrap();
    let (owner, _stop) = controls::Controls::default()
        .acquire("run", "", "client", None, controls::Origin::Network).await.unwrap();
    let mut proxies = Proxies::for_test(&cfg, &owner);
    let groups = proxies.groups.clone();
    let lock = groups.hold_creation().await;
    let mut req = json!({"proxy_name":"demo","group":"workers"});
    let mut pending = Box::pin(proxies.register(&req));
    assert!(futures::poll!(&mut pending).is_pending());
    drop(pending);
    drop(lock);
    assert_eq!(events(&proxies.pool.state), json!([]));
    let remote = proxies.register(&req).await.unwrap();
    let port: u16 = remote[1..].parse().unwrap();
    let old_id = proxies.entries["demo"].active.id();
    proxies.entries.remove("demo").unwrap().withdraw().await;
    req["remote_port"] = json!(port);
    req["group"] = json!("");
    assert_eq!(proxies.register(&req).await.unwrap(), remote);
    assert_ne!(proxies.entries["demo"].active.id(), old_id);
    proxies.entries.remove("demo").unwrap().withdraw().await;
    tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    assert_eq!(proxies.port_slots.unwrap().available_permits(), 1);
    assert_eq!(events(&proxies.pool.state).as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn failed_multi_domain_registration_preserves_owner_and_releases_name() {
    let cfg = serde_json::from_value(json!({"tcpmuxHTTPConnectPort":443})).unwrap();
    let (owner, _stop) = controls::Controls::default()
        .acquire("run", "", "client", None, controls::Origin::Network).await.unwrap();
    let mut proxies = Proxies::for_test(&cfg, &owner);
    let mut req = json!({"proxy_type":"tcpmux","multiplexer":"httpconnect",
                         "proxy_name":"first","custom_domains":["used.test"]});
    proxies.register(&req).await.unwrap();
    req["proxy_name"] = json!("second");
    req["custom_domains"] = json!(["free.test", "used.test"]);
    assert!(proxies.register(&req).await.is_err());
    assert!(proxies.connect_routes.find_connect("free.test", None).is_none());
    let (_, first) = proxies.connect_routes.find_connect("used.test", None).unwrap();
    assert_eq!(first.registration.get().unwrap().id, proxies.entries["first"].active.id());
    assert_eq!(events(&proxies.pool.state).as_array().unwrap().len(), 1);
    req["custom_domains"] = json!(["free.test"]);
    assert_eq!(proxies.register(&req).await.unwrap(), "free.test");
}

#[tokio::test]
async fn http_group_policy_conflicts_never_publish_or_displace_members() {
    let cfg = serde_json::from_value(json!({"vhostHTTPPort": 80})).unwrap();
    let (owner, _stop) = controls::Controls::default()
        .acquire("run", "", "client", None, controls::Origin::Network).await.unwrap();
    let mut proxies = Proxies::for_test(&cfg, &owner);
    let mut req = json!({"proxy_type":"http", "proxy_name":"one", "custom_domains":["app.test"],
        "group":"api", "group_key":"shared", "http_user":"user", "http_pwd":"secret",
        "host_header_rewrite":"origin.internal", "headers":{"X-Edge":"A"}, "response_headers":{"X-App":"B"}});
    proxies.register(&req).await.unwrap();
    let before = events(&proxies.pool.state);
    req["proxy_name"] = json!("two");
    for (field, value) in [
        ("http_user",json!("other")), ("http_pwd",json!("different")), ("route_by_http_user",json!("reader")),
        ("host_header_rewrite",json!("other.internal")), ("headers",json!({"x-edge":"a"})),
        ("response_headers",json!({"X-App":"b"})), ("headers",json!({})), ("response_headers",Value::Null),
    ] {
        let mut changed = req.clone();
        changed[field] = value;
        assert_eq!(proxies.register(&changed).await.unwrap_err().to_string(), "group params invalid");
        changed["group_key"] = json!("wrong");
        assert_eq!(proxies.register(&changed).await.unwrap_err().to_string(), "group auth failed");
        assert_eq!(events(&proxies.pool.state), before);
        assert_eq!(proxies.entries.len(), 1);
        assert!(!proxies.names.0.lock().unwrap().contains("two"));
    }
    req["headers"] = json!({"x-edge":"A"});
    req["response_headers"] = json!({"x-APP":"B"});
    proxies.register(&req).await.unwrap();
    proxies.entries.remove("one");
    req["proxy_name"] = json!("three");
    req["http_user"] = json!("");
    req["http_pwd"] = json!("");
    assert!(proxies.register(&req).await.is_err());
    proxies.entries.remove("two");
    proxies.register(&req).await.unwrap();
    req["proxy_name"] = json!("four");
    req["http_pwd"] = json!("private");
    assert!(proxies.register(&req).await.is_err());
}

#[tokio::test]
async fn pending_backend_does_not_displace_ready_group_members() {
    let cfg = serde_json::from_value(json!({"tcpmuxHTTPConnectPort":443})).unwrap();
    let (owner, _stop) = controls::Controls::default()
        .acquire("run", "", "client", None, controls::Origin::Network).await.unwrap();
    let mut proxies = Proxies::for_test(&cfg, &owner);
    let req = json!({"proxy_type":"tcpmux","multiplexer":"httpconnect",
                     "proxy_name":"ready","custom_domains":["app.test"],"group":"pool"});
    proxies.register(&req).await.unwrap();
    let routes = &proxies.connect_routes;
    let selected = || routes.find_connect("app.test", None).unwrap().1;
    let mut new = (*selected()).clone();
    new.name = "pending".into();
    new.registration = Default::default();
    let id = new.registration.clone();
    let spec = GroupSpec { name:"pool", key:"", domain:"app.test".into() };
    let (_lease, _) = routes.register(false, &["app.test".into()], &[String::new()], new,
        Policy::parse(&req, "tcpmux").unwrap(), Some(spec)).unwrap();
    assert_eq!(selected().name, "ready");
    assert_eq!(selected().name, "ready");
    id.set(crate::work::Registration { id: 42, port: Some(443) }).unwrap();
    assert_ne!(selected().name, selected().name);
}

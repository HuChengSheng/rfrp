use crate::compat::dashboard;
use super::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};

fn test_password() -> String {
    STANDARD.encode(rand::random::<[u8; 24]>())
}

async fn fixture() -> (Client, TcpListener) {
    fixture_with_password(&test_password()).await
}

async fn fixture_with_password(password: &str) -> (Client, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::http("127.0.0.1", listener.local_addr().unwrap().port()).unwrap()
        .with_auth("op", password).unwrap();
    (client, listener)
}

async fn accept(listener: &TcpListener, target: &str) -> TcpStream {
    let (mut socket, _) = timeout(Duration::from_secs(2), listener.accept()).await.unwrap().unwrap();
    let mut request = vec![];
    while !request.ends_with(b"\r\n\r\n") {
        assert!(request.len() < 2048);
        request.push(socket.read_u8().await.unwrap());
    }
    assert!(request.starts_with(format!("GET {target} HTTP/1.1\r\n").as_bytes()));
    socket
}

async fn released(mut socket: TcpStream) {
    let eof = timeout(Duration::from_secs(2), socket.read_u8()).await.expect("HTTP driver kept socket open");
    assert!(matches!(eof.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset));
}

async fn dashboard_reply(listener: &TcpListener, path: &str, body: &str) {
    let mut socket = accept(listener, path).await;
    let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    socket.write_all(raw.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn dashboard_rejects_mismatched_owner_and_scopes() {
    let (c, l) = fixture().await;
    let detail = r#"{"code":200,"msg":"success","data":{"user":"east","clientID":"a/b","runID":"a","key":"east.a/b","online":true,"hostname":"h","firstConnectedAt":1,"lastConnectedAt":2,"status":{"phase":"online","curConns":0,"proxyCount":1}}}"#;
    let (answer, ()) = tokio::join!(c.dashboard_client("east.a/b", Some("west")),
        dashboard_reply(&l, "/api/v2/clients/east%2Ea%2Fb?user=west", detail));
    assert!(matches!(answer, Err(Error::InvalidResponse)));
    let q = dashboard::Query { page_size: 1, user: Some(""), client_id: Some("a+b"), ..Default::default() };
    let body = r#"{"code":200,"msg":"success","data":{"total":1,"page":1,"pageSize":1,"items":[{"name":"demo","user":"other","clientID":"a+b","status":{"phase":"online","todayTrafficIn":0,"todayTrafficOut":0,"curConns":1}}]}}"#;
    let (answer, ()) = tokio::join!(c.dashboard_proxies(q),
        dashboard_reply(&l, "/api/v2/proxies?page=1&pageSize=1&user=&clientID=a%2Bb", body));
    assert!(matches!(answer, Err(Error::InvalidResponse)));
}

#[tokio::test]
async fn dashboard_validates_pages_envelope_and_names() {
    let password = test_password();
    let (c, l) = fixture_with_password(&password).await;
    let reflected = serde_json::json!({"code":401,"msg":password,"data":null}).to_string();
    for body in [
        r#"{"code":200,"msg":"success","data":{"total":1,"page":1,"pageSize":50,"items":[]}}"#,
        r#"{"code":200,"msg":"success","data":{"total":0,"page":2,"pageSize":50,"items":[]}}"#,
        r#"{"code":200,"msg":"success","data":{"total":0,"page":1,"pageSize":200,"items":[]}}"#,
        &reflected,
        r#"{"code":200,"code":200,"msg":"success","data":{"total":0,"page":1,"pageSize":50,"items":[]}}"#,
    ] {
        let (answer, ()) = tokio::join!(c.dashboard_users(Default::default()),
            dashboard_reply(&l, "/api/v2/users?page=1&pageSize=50", body));
        assert!(matches!(answer, Err(Error::InvalidResponse)));
    }
    for name in ["", ".", "..", "a\nb"] {
        assert!(matches!(c.dashboard_proxy(name).await, Err(Error::InvalidArgument)));
    }
    for (page, page_size) in [(0,1), (1,201), (1,0), (u64::MAX,200)] {
        let q = dashboard::Query { page, page_size, ..Default::default() };
        assert!(matches!(c.dashboard_users(q).await, Err(Error::InvalidArgument)));
    }
}

#[tokio::test]
async fn dashboard_accepts_redaction_but_rejects_other_names_and_types() {
    use serde_json::json;
    let (c, l) = fixture().await;
    let mut row = json!({"code":200,"msg":"success","data":{"name":"a/b+%","user":"u","clientID":"a",
        "status":{"phase":"online","todayTrafficIn":42,"todayTrafficOut":9,"curConns":0}}});
    let path = "/api/v2/proxies/a%2Fb%2B%25";
    let body = row.to_string();
    let (answer, ()) = tokio::join!(c.dashboard_proxy("a/b+%"), dashboard_reply(&l, path, &body));
    assert!(answer.unwrap().spec.is_none());
    row["data"]["spec"] = json!({"type":"tcp","tcp":{"remotePort":6000,"metadatas":{"pwd":"secret"}}});
    let body = row.to_string();
    let (answer, ()) = tokio::join!(c.dashboard_proxy("a/b+%"), dashboard_reply(&l, path, &body));
    let proxy = answer.unwrap();
    assert_eq!(proxy.spec.as_ref().unwrap().remote_port, Some(6000));
    assert!(!serde_json::to_string(&proxy).unwrap().contains("secret"));
    for invalid in [json!({"type":"udp","tcp":{}}), json!({"type":"tcp","tcp":{},"http":{}})] {
        row["data"]["spec"] = invalid;
        let body = row.to_string();
        let (answer, ()) = tokio::join!(c.dashboard_proxy("a/b+%"), dashboard_reply(&l, path, &body));
        assert!(matches!(answer, Err(Error::InvalidResponse)));
    }
    row["data"]["name"] = json!("other");
    row["data"].as_object_mut().unwrap().remove("spec");
    let body = row.to_string();
    let (answer, ()) = tokio::join!(c.dashboard_proxy("a/b+%"), dashboard_reply(&l, path, &body));
    assert!(matches!(answer, Err(Error::InvalidResponse)));
}

#[tokio::test]
async fn dashboard_traffic_requires_seven_consecutive_calendar_days() {
    use serde_json::json;
    let (c,l) = fixture().await;
    let mut row = json!({"code":200, "msg":"success","data":{"name":"test","unit":"bytes","granularity":"day",
        "history":(1..=7).map(|i| json!({"date":format!("2026-01-0{i}"),"trafficIn":0,"trafficOut":0})).collect::<Vec<_>>()}});
    for (key, value) in [("unit","bytes"), ("unit","bits"), ("unit","bytes")] {
        row["data"][key] = json!(value);
        let body = row.to_string();
        let (answer, ()) = tokio::join!(c.dashboard_traffic("test"), dashboard_reply(&l, "/api/v2/proxies/test/traffic", &body));
        let valid = value == "bytes" && row["data"]["history"][2]["date"] == "2026-01-03";
        assert_eq!(answer.is_ok(), valid);
        row["data"]["history"][2]["date"] = json!("2026-01-04");
    }
}

#[tokio::test]
async fn abort_and_timeout_release_pending_body_and_allow_reuse() {
    let (client, listener) = fixture().await;
    for cancel in [true, false] {
        let api = client.clone().with_timeout(Duration::from_millis(500));
        let task = tokio::spawn(async move { api.get_all_proxy_status().await });
        let mut socket = accept(&listener, "/api/status").await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{").await.unwrap();
        if cancel {
            task.abort();
            assert!(task.await.is_err_and(|e| e.is_cancelled()));
        } else {
            assert!(matches!(task.await, Ok(Err(Error::Timeout))));
        }
        released(socket).await;
    }
    let server = async {
        let mut socket = accept(&listener, "/api/status").await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").await.unwrap();
    };
    let (result, ()) = tokio::join!(client.get_all_proxy_status(), server);
    assert!(result.unwrap().is_empty());
}

#[tokio::test]
async fn exact_response_boundary_and_oversized_writes() {
    let (client, listener) = fixture().await;
    let body = "x".repeat(LIMIT + 1);
    assert!(matches!(client.update_config(&body).await, Err(Error::TooLarge)));
    for size in [LIMIT, LIMIT + 1] {
        let server = async {
            let mut socket = accept(&listener, "/api/config").await;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n").as_bytes()).await.unwrap();
            socket.write_all(&body.as_bytes()[..size]).await.unwrap();
            released(socket).await;
        };
        let (result, ()) = tokio::join!(client.get_config(), server);
        if size == LIMIT {
            assert_eq!(result.unwrap().content.len(), size);
        } else {
            assert!(matches!(result, Err(Error::TooLarge)));
        }
    }
}

#[tokio::test]
async fn refuse_redirects_and_do_not_leak_invalid_responses() {
    let password = test_password();
    let (client, listener) = fixture_with_password(&password).await;
    for code in [302, 403, 409, 200] {
        let server = async {
            let mut socket = accept(&listener, "/api/status").await;
            let raw = format!("HTTP/1.1 {code} test\r\nLocation: /other\r\nContent-Length: {}\r\n\r\n{password}", password.len());
            socket.write_all(raw.as_bytes()).await.unwrap();
            released(socket).await;
        };
        let (result, ()) = tokio::join!(client.get_all_proxy_status(), server);
        let error = result.err().unwrap();
        let description = format!("{error:?} {error}");
        assert!(!description.contains(&password));
        assert!(!description.contains(&STANDARD.encode(format!("op:{password}"))));
        assert!(matches!((code, error),
            (302, Error::Rejected(302)) | (403, Error::Unauthorized(403))
            | (409, Error::Conflict(409)) | (200, Error::InvalidResponse)));
    }
}

#[tokio::test]
async fn store_rejects_ambiguous_or_inconsistent_definitions() {
    use crate::StoreKind::{Proxy, Visitor};
    use serde_json::json;
    let (client, listener) = fixture().await;
    let item = json!({"name":"docs","type":"tcp","tcp":{"remotePort":7001}});
    assert!(matches!(client.create_store(Visitor, &item).await, Err(Error::InvalidArgument)));
    assert!(matches!(client.update_store(Proxy, "other", &item).await, Err(Error::InvalidArgument)));
    for invalid in ["", " ", "..", ".", "foo/bar", "example\n"] {
        assert!(matches!(client.delete_store(Visitor, invalid).await, Err(Error::InvalidArgument)));
    }
    for invalid in [
        json!({"name":"x","type":"tcp","tcp":{},"udp":{}}),
        json!({"name":"x","type":"udp","tcp":{}}),
        json!({"name":"x","type":"tcp","tcp":{"name":"y"}}),
        json!({"name":"x","type":"tcp","tcp":{"type":"udp"}}),
    ] {
        assert!(matches!(client.create_store(Proxy, &invalid).await, Err(Error::InvalidArgument)));
    }
    let big = json!({"name":"x","type":"tcp","tcp":{"metadatas":{"k":"x".repeat(1024*1024)}}});
    assert!(matches!(client.create_store(Proxy, &big).await, Err(Error::TooLarge)));
    let server = async {
        let mut socket = accept(&listener, "/api/store/proxies/doc%20%2B%25%3F%23").await;
        let body = r#"{"name":"other","type":"tcp","tcp":{"name":"other","type":"tcp"}}"#;
        let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        socket.write_all(raw.as_bytes()).await.unwrap();
    };
    let (result, ()) = tokio::join!(client.get_store(Proxy, "doc +%?#"), server);
    assert!(matches!(result, Err(Error::InvalidResponse)));
    for body in [
        "[]", "null", r#"{"proxies":{}}"#, r#"{"proxies":[],"proxies":[]}"#,
        r#"{"proxies":[{"name":"x","type":"tcp","tcp":{"name":"x","type":"tcp"}},{"name":"x","type":"udp","udp":{"name":"x","type":"udp"}}]}"#,
    ] {
        let server = async {
            let mut socket = accept(&listener, "/api/store/proxies").await;
            let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            socket.write_all(raw.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.list_store(Proxy), server);
        assert!(matches!(result, Err(Error::InvalidResponse)));
    }
}

#[tokio::test]
async fn encode_visitor_name_and_reject_ambiguous_queries() {
    let (client, listener) = fixture().await;
    assert!(matches!(client.paths(Some("n"), Some("a")).await, Err(Error::InvalidArgument)));
    let server = async {
        let mut socket = accept(&listener, "/api/paths?name=path%20%2B%20%25%26%3D%3F%2F%23").await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n{\"items\":[]}").await.unwrap();
    };
    let (response, ()) = tokio::join!(client.paths(Some("path + %&=?/#"), None), server);
    assert_eq!(response.unwrap()["items"], serde_json::json!([]));
}

#[tokio::test]
async fn event_filters_and_reverse_cursors_are_checked() {
    let (client, listener) = fixture().await;
    assert!(matches!(client.events(Some(""), None).await, Err(Error::InvalidArgument)));
    let name = "n + %&=?/#";
    let event = |id: u64, owner: &str| serde_json::json!({
        "id": id, "occurred_unix": 512, "resource": "client", "resource_id": 1,
        "event": "connected", "client_id": owner, "run_id": "r"
    });
    for (rows, cursor, valid) in [
        (vec![event(102, name), event(100, name)], Some(100), true),
        (vec![event(103, name)], None, false),
        (vec![event(100, name), event(101, name)], None, false),
        (vec![event(100, name), event(100, name)], None, false),
        (vec![event(100, "other")], None, false),
        (vec![event(100, name)], Some(99), false),
        (vec![], Some(0), false),
        ((1..=101).rev().map(|n| event(n, name)).collect(), None, false),
    ] {
        let body = serde_json::json!({"items": rows, "next_after": cursor, "discarded": 9}).to_string();
        let server = async {
            let path = "/api/rfrp/v1/events?client=n%20%2B%20%25%26%3D%3F%2F%23&after=103";
            let mut socket = accept(&listener, path).await;
            let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            socket.write_all(raw.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.events(Some(name), Some(103)), server);
        if valid {
            let page = result.unwrap();
            assert_eq!(page.next_after, Some(100));
            assert_eq!(page.discarded, 9);
            assert_eq!(page.items[0].event, EventKind::Connected);
        } else {
            assert!(matches!(result, Err(Error::InvalidResponse)));
        }
    }
}

#[tokio::test]
async fn login_events_reject_missing_or_mismatched_ownership() {
    use serde_json::json;
    let (client, listener) = fixture().await;
    assert!(matches!(client.login_events(0, None).await, Err(Error::InvalidArgument)));
    let session = json!({"id":1,"occurred_unix":1,"resource":"client","resource_id":17,
        "login_id":17,"event":"connected","client_id":"edge","run_id":"same"});
    let mapping = json!({"id":2,"occurred_unix":2,"resource":"proxy","resource_id":19,
        "login_id":17,"event":"registered","client_id":"edge","run_id":"same"});
    for (field, value) in [("login_id", json!(17)), ("login_id", json!(23)),
            ("login_id", json!(null)), ("resource_id", json!(16)), ("event", json!("disconnected"))] {
        let mut candidate = mapping.clone();
        candidate[field] = value;
        let valid = candidate == mapping;
        let body = json!({"items":[candidate,session],"next_after":null,"discarded":0}).to_string();
        let server = async {
            let mut socket = accept(&listener, "/api/rfrp/v1/events?login=17&after=3").await;
            let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            socket.write_all(raw.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.login_events(17, Some(3)), server);
        if valid {
            assert_eq!(result.unwrap().items.len(), 2);
        } else {
            assert!(matches!(result, Err(Error::InvalidResponse)));
        }
    }
}

#[tokio::test]
async fn mapping_events_never_return_mixed_or_unfiltered_history() {
    use serde_json::json;

    let (client, listener) = fixture().await;
    assert!(matches!(client.mapping_events(0, None).await, Err(Error::InvalidArgument)));
    let registered = json!({
        "id": 101, "occurred_unix": 512, "resource": "proxy", "resource_id": 42,
        "event": "registered", "client_id": "nas", "run_id": "r", "name": "docs",
        "type": "tcp", "port": 6000
    });
    let mut withdrawn = registered.clone();
    withdrawn["id"] = json!(103);
    withdrawn["event"] = json!("withdrawn");
    let mut missing_id = registered.clone();
    missing_id.as_object_mut().unwrap().remove("resource_id");
    let mut replacement = registered.clone();
    replacement["resource_id"] = json!(43);
    let mut session = registered.clone();
    session["resource"] = json!("client");
    session["event"] = json!("connected");
    let mut wrong_kind = registered.clone();
    wrong_kind["event"] = json!("disconnected");
    for (rows, after, valid) in [
        (vec![withdrawn.clone(), registered.clone()], None, true),
        (vec![registered.clone()], Some(103), true),
        (vec![], Some(101), true),
        (vec![registered], Some(101), false),
        (vec![withdrawn, replacement], None, false),
        (vec![missing_id], None, false),
        (vec![session], None, false),
        (vec![wrong_kind], None, false),
    ] {
        let body = json!({"items": rows, "next_after": null, "discarded": 4}).to_string();
        let server = async {
            let mut path = String::from("/api/rfrp/v1/events?mapping=42");
            if let Some(cursor) = after { path.push_str(&format!("&after={cursor}")); }
            let mut socket = accept(&listener, &path).await;
            let raw = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            socket.write_all(raw.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.mapping_events(42, after), server);
        if valid {
            let page = result.unwrap();
            assert_eq!(serde_json::to_value(page.items).unwrap(), json!(rows));
            assert_eq!(page.discarded, 4);
        } else {
            assert!(matches!(result, Err(Error::InvalidResponse)));
        }
    }
}

#[tokio::test]
async fn old_gateway_rejection_does_not_widen_mapping_query() {
    let (client, listener) = fixture().await;
    for status in [400, 404] {
        let server = async {
            let mut socket = accept(&listener, "/api/rfrp/v1/events?mapping=42").await;
            let raw = format!("HTTP/1.1 {status} unsupported\r\nContent-Length: 0\r\n\r\n");
            socket.write_all(raw.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.mapping_events(42, None), server);
        assert!(matches!((status, result), (400, Err(Error::Rejected(400))) | (404, Err(Error::NotFound))));
    }
}

#[test]
fn native_compression_fields_round_trip_by_resource() {
    let mapping = serde_json::json!({
        "id": 3, "client_id": "nas", "run_id": "r", "since_unix": 10, "name": "docs",
        "port": 6000, "type": "tcp", "compression_enabled": true, "compression": "auto"
    });
    let live: LiveMapping = serde_json::from_value(mapping.clone()).unwrap();
    let m: Mapping = serde_json::from_value(mapping.clone()).unwrap();
    assert_eq!(live.compression, Some(CompressionPolicy::Auto));
    assert_eq!(serde_json::to_value(m).unwrap(), mapping);
    let mut private = mapping;
    private.as_object_mut().unwrap().remove("port");
    private["type"] = "ptcp".into();
    let m: Mapping = serde_json::from_value(private.clone()).unwrap();
    assert_eq!(m.port, None);
    assert_eq!(serde_json::to_value(m).unwrap(), private);
    let flow = serde_json::json!({
        "id": 7, "client_id": "nas", "run_id": "r", "since_unix": 10, "proxy": "ssh",
        "mapping_id": 4, "peer": "127.0.0.1:9000", "type": "ptcp", "compression_enabled": false,
        "compression": "off", "private_path": "direct", "provider_compression": "on", "access_compression": "off"
    });
    let live: LiveConnection = serde_json::from_value(flow.clone()).unwrap();
    let c: Connection = serde_json::from_value(flow.clone()).unwrap();
    assert_eq!(live.private_path, Some(PrivatePath::Direct));
    assert_eq!(live.provider_compression, Some(CompressionPolicy::On));
    assert_eq!(live.access_compression, Some(CompressionPolicy::Off));
    assert_eq!(serde_json::to_value(c).unwrap(), flow);
}

#[test]
fn legacy_connection_without_mapping_id_round_trips() {
    let old = serde_json::json!({
        "id": 7, "client_id": "nas", "run_id": "a", "since_unix": 10, "proxy": "docs",
        "peer": "127.0.0.1:9000", "type": "tcp", "compression_enabled": true,
        "traffic": {"sent_plain": 10, "received_plain": 15, "sent_framed": 20, "received_framed": 25}
    });
    let flow: Connection = serde_json::from_value(old.clone()).unwrap();
    assert!(flow.mapping_id.is_none());
    assert_eq!(serde_json::to_value(flow).unwrap(), old);
}

#[tokio::test]
async fn store_snapshot_requires_one_strong_tag_and_same_client() {
    use crate::StoreKind::Proxy;
    use serde_json::json;
    let (client, listener) = fixture().await;
    let (other, _) = fixture().await;
    let valid = format!("ETag: \"rfrp-store-{}\"\r\n", "a".repeat(32));
    for (header, versioned) in [
        (String::new(), false),
        ("ETag: *\r\n".to_owned(), false),
        (valid.replace("ETag: ", "ETag: W/"), false),
        (valid.repeat(2), false),
        (valid, true),
    ] {
        let server = async {
            let mut stream = accept(&listener, "/api/store/proxies/one").await;
            let doc = r#"{"name":"one","type":"tcp","tcp":{"name":"one","type":"tcp"}}"#;
            let reply = format!("HTTP/1.1 200 OK\r\n{header}Content-Length: {}\r\n\r\n{doc}", doc.len());
            stream.write_all(reply.as_bytes()).await.unwrap();
        };
        let (snapshot, ()) = tokio::join!(client.get_store_snapshot(Proxy, "one"), server);
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot.versioned(), versioned);
        assert!(matches!(other.delete_store_if_current(&snapshot).await, Err(Error::InvalidArgument)));
        if !versioned {
            assert!(matches!(client.delete_store_if_current(&snapshot).await, Err(Error::Unversioned)));
        } else {
            let doc = json!({"name":"two","type":"tcp","tcp":{}});
            assert!(matches!(client.update_store_if_current(&snapshot, &doc).await, Err(Error::InvalidArgument)));
        }
    }
}

#[tokio::test]
async fn conditional_save_rejects_foreign_snapshots_and_invalid_etags() {
    let (client, listener) = fixture().await;
    let server = async {
        let mut socket = accept(&listener, "/api/config").await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nETag: *\r\nContent-Length: 3\r\n\r\nold").await.unwrap();
    };
    let (snapshot, ()) = tokio::join!(client.get_config(), server);
    let snapshot = snapshot.unwrap();
    assert!(!snapshot.versioned());
    assert!(matches!(client.update_config_if_current(&snapshot, "next").await, Err(Error::Unversioned)));
    let (other, _) = fixture().await;
    assert!(matches!(other.update_config_if_current(&snapshot, "next").await, Err(Error::InvalidArgument)));
}

#[test]
fn plaintext_requires_loopback_and_unambiguous_auth() {
    for host in ["0.0.0.0", "::", "192.0.2.1", "localhost.example", "127.0.0.1:80", "user@localhost"] {
        assert!(Client::http(host, 1234).is_err());
    }
    let local = Client::http("::1", 7400).unwrap();
    assert_eq!(local.authority, "[::1]:7400");
    assert!(local.with_auth("user:admin", &test_password()).is_err());
    assert!(Client::http("127.0.0.1", 0).is_err());
}

#[tokio::test]
async fn live_rejects_wrong_scope_order_and_nonadvancing_page() {
    let (client, listener) = fixture().await;
    let instance = "1".repeat(32);
    let q = LiveQuery { user: Some("u +&"), client: Some("office"), port: Some(6000),
                        instance: Some(&instance), ..Default::default() };
    let mapping = |id| serde_json::json!({"id":id, "user":"u +&", "client_id":"office",
        "run_id":"run", "since_unix":1234,"name":"u +&.api","port":6000,"type":"tcp"});
    let base = serde_json::json!({"mode":"frp", "instance_id":instance, "revision":3,
        "sampled_at_unix_ms":1234000, "items":[mapping(2), mapping(3)], "next_cursor":null});
    for case in ["ok", "restart", "owner", "port", "client", "order", "repeated", "extra", "cursor"] {
        let mut page = base.clone();
        match case {
            "restart" => page["instance_id"] = "2".repeat(32).into(),
            "owner" => page["items"][0]["user"] = "other".into(),
            "port" => page["items"][1]["port"] = 6001.into(),
            "client" => page["items"][1]["client_id"] = "foreign".into(),
            "order" => page["items"][1]["id"] = 1.into(),
            "repeated" => page["items"][1]["id"] = 2.into(),
            "extra" => page["items"] = (1..=101).map(mapping).collect(),
            "cursor" => page["next_cursor"] = "a".repeat(80).into(),
            _ => {}
        }
        let server = async {
            let uri = format!("/api/rfrp/v2/mappings?client=office&user=u%20%2B%26&port=6000&instance={instance}");
            let mut socket = accept(&listener, &uri).await;
            let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{page}", page.to_string().len());
            socket.write_all(response.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.live_mappings(q), server);
        if case == "ok" {
            let page = result.unwrap();
            assert_eq!(page.same_instance().instance, Some(instance.as_str()));
        } else {
            assert!(matches!(result, Err(Error::InvalidResponse)), "{case}");
        }
    }
}

#[tokio::test]
async fn live_type_filters_reject_mixed_rows_and_invalid_scopes() {
    let (client, listener) = fixture().await;
    let q = LiveQuery { kind: Some("tcp"), ..Default::default() };
    for invalid in ["", "TCP", "unknown", "tcp&user=x"] {
        let query = LiveQuery { kind: Some(invalid), ..Default::default() };
        assert!(matches!(client.live_mappings(query).await, Err(Error::InvalidArgument)));
    }
    assert!(matches!(client.live_clients(q).await, Err(Error::InvalidArgument)));
    assert!(matches!(client.live_client(1,q).await, Err(Error::InvalidArgument)));
    assert!(matches!(client.live_mapping(3,q).await, Err(Error::InvalidArgument)));
    assert!(matches!(client.live_connection(7,q).await, Err(Error::InvalidArgument)));
    for resource in ["mappings","connections"] {
        for kind in ["tcp","udp"] {
            let reply = async {
                let mut socket = accept(&listener, &format!("/api/rfrp/v2/{resource}?type=tcp")).await;
                let data = serde_json::json!({"mode":"frp","instance_id":"0".repeat(32),"revision":1,
                    "sampled_at_unix_ms":10,"next_cursor":null,"items":[{"id":7,"run_id":"r","client_id":"nas",
                    "since_unix":1,"name":"docs","type":kind,"proxy":"docs","mapping_id":3,"peer":"127.0.0.1:8600"}]}).to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{data}",data.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            };
            let request = async {
                if resource == "mappings" { client.live_mappings(q).await.map(|p| p.items.len()) }
                else { client.live_connections(q).await.map(|p| p.items.len()) }
            };
            let (result, ()) = tokio::join!(request, reply);
            if kind == "tcp" { assert_eq!(result.unwrap(), 1); }
            else { assert!(matches!(result, Err(Error::InvalidResponse))); }
        }
    }
}

#[tokio::test]
async fn live_connection_ports_are_optional_but_must_match_when_filtered() {
    let (client, listener) = fixture().await;
    let q = LiveQuery { port:Some(6000), ..Default::default() };
    assert!(matches!(client.connections_by_port(0, None).await, Err(Error::InvalidArgument)));
    assert!(matches!(client.live_clients(q).await, Err(Error::InvalidArgument)));
    assert!(matches!(client.live_connection(7, q).await, Err(Error::InvalidArgument)));
    for port in [None, Some(6000), Some(6001)] {
        let mut flow = serde_json::json!({"id":7,"run_id":"r","client_id":"nas","since_unix":1,
            "type":"tcp","proxy":"docs","mapping_id":3,"peer":"127.0.0.1:8600","compression_enabled":false});
        if let Some(n) = port { flow["port"] = n.into(); }
        let serve = |version: u8, flow: serde_json::Value| {
            let listener = &listener;
            async move {
                let uri = format!("/api/rfrp/v{version}/connections?port=6000");
                let mut socket = accept(listener, &uri).await;
                let data = serde_json::json!({"mode":"native","instance_id":"0".repeat(32),"revision":1,
                    "sampled_at_unix_ms":10,"items":[flow],"next_after":null,"next_cursor":null}).to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{data}",data.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        };
        let (v1, ()) = tokio::join!(client.connections_by_port(6000,None), serve(1, flow.clone()));
        let (v2, ()) = tokio::join!(client.live_connections(q), serve(2, flow));
        if port == Some(6000) {
            assert_eq!(v1.unwrap().items[0].port, Some(6000));
            assert_eq!(v2.unwrap().items[0].port, Some(6000));
        } else {
            assert!(matches!(v1, Err(Error::InvalidResponse)));
            assert!(matches!(v2, Err(Error::InvalidResponse)));
        }
    }
}

#[tokio::test]
async fn live_rejects_mixed_ancestry_and_unsupported_servers() {
    let (client, listener) = fixture().await;
    let q = LiveQuery::default();
    assert!(matches!(client.live_connection(0, q).await, Err(Error::InvalidArgument)));
    assert!(matches!(client.live_clients(LiveQuery { cursor: Some("bad"), ..q }).await, Err(Error::InvalidArgument)));
    for code in [200, 401, 404, 409] {
        let server = async {
            let mut socket = accept(&listener, "/api/rfrp/v2/connections/7").await;
            let data = serde_json::json!({"mode":"frp","instance_id":"0".repeat(32),"revision":1,
                "sampled_at_unix_ms":10,"items":[], "next_cursor":null,
                "client":{"id":1,"run_id":"a","client_id":"shared","user":"east","since_unix":1},
                "mapping":{"id":3,"run_id":"a","client_id":"shared","user":"east","since_unix":1,
                           "name":"east.app","type":"tcp","port":6000},
                "connection":{"id":7,"run_id":"b","client_id":"shared","user":"west","since_unix":1,
                              "type":"tcp","proxy":"west.app","mapping_id":3,"peer":"127.0.0.1:1234"}
            }).to_string();
            let response = format!("HTTP/1.1 {code} test\r\nContent-Length: {}\r\n\r\n{data}", data.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(client.live_connection(7, q), server);
        assert!(matches!((code, result), (200, Err(Error::InvalidResponse))
            | (401, Err(Error::Unauthorized(401))) | (404, Err(Error::NotFound)) | (409, Err(Error::Conflict(409)))));
    }
}

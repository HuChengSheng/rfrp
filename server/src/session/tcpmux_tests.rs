use super::*;
use std::collections::HashSet;

#[tokio::test]
async fn tcpmux_group_conflicts_leave_the_live_route_and_last_withdrawal_releases_it() {
    let cfg = serde_json::from_value(json!({
        "tcpmuxHTTPConnectPort": 443, "vhostHTTPPort": 80, "maxPortsPerClient": 1
    })).unwrap();
    let (owner, _stop) = controls::Controls::default().acquire("run", "", "client", None, controls::Origin::Network).await.unwrap();
    let mut proxies = Proxies::for_test(&cfg, &owner);
    let member = json!({
        "proxy_type": "tcpmux", "proxy_name": "first", "custom_domains": ["app.test"],
        "multiplexer": "httpconnect", "group": "pool", "group_key": "key",
        "http_user": "reader", "http_pwd": "secret"
    });
    assert_eq!(proxies.register(&member).await.unwrap(), "app.test");
    let mut second = member.clone();
    second["proxy_name"] = json!("second");
    for (field, value, err) in [
        ("custom_domains", json!(["other.test"]), "group params invalid"),
        ("route_by_http_user", json!("other"), "group params invalid"),
        ("http_user", json!("other"), "group params invalid"),
        ("http_pwd", json!("other"), "group params invalid"),
        ("group_key", json!("other"), "group auth failed"),
        ("custom_domains", json!(["app.test", "other.test"]), "group params invalid"),
    ] {
        let mut conflict = second.clone();
        conflict[field] = value;
        assert_eq!(proxies.register(&conflict).await.unwrap_err().to_string(), err);
    }
    assert!(proxies.connect_routes.find_connect("other.test", None).is_none());
    assert_eq!(proxies.register(&second).await.unwrap(), "app.test");
    assert_eq!(proxies.port_slots.as_ref().unwrap().available_permits(), 1);

    let mut http = member.clone();
    http["proxy_type"] = json!("http");
    http["proxy_name"] = json!("web");
    http.as_object_mut().unwrap().remove("multiplexer");
    proxies.register(&http).await.unwrap();

    let connect_routes = proxies.connect_routes.clone();
    let selected = || connect_routes.find_connect("APP.TEST", None).unwrap().1.name.clone();
    assert_eq!(HashSet::from([selected(), selected()]), HashSet::from(["first".into(), "second".into()]));
    proxies.entries.remove("first");
    assert_eq!(selected(), "second");
    proxies.entries.remove("second");
    assert!(connect_routes.find_connect("app.test", None).is_none());

    let mut replacement = member;
    replacement["group_key"] = json!("fresh-key");
    replacement["http_pwd"] = json!("fresh-password");
    proxies.register(&replacement).await.unwrap();
    assert_eq!(selected(), "first");
}

use super::{reply, resources, Reply};
use crate::admin::{web::{Filters, Page, View}, State};
use chrono::{DateTime, Utc};
use hyper::{body::Bytes, header::{self, HeaderValue}, StatusCode, Uri};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::Value;
use std::fmt::Write;

const NAV: [(&str, &str); 5] = [
    ("/", "总览"), ("/ui/clients", "客户端"), ("/ui/mappings", "端口映射"),
    ("/ui/connections", "活动连接"), ("/ui/events", "历史事件"),
];

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}
fn text(row: &Value, key: &str) -> String { escape(row[key].as_str().unwrap_or("—")) }
fn id(row: &Value) -> u64 { row["id"].as_u64().expect("registry record has numeric ID") }
fn port(row: &Value) -> String { row["port"].as_u64().map_or_else(|| "—".into(), |p| p.to_string()) }
fn traffic(row: &Value) -> String {
    let bytes = &row["traffic"];
    if let (Some(up), Some(down)) = (bytes["sent_framed"].as_u64(), bytes["received_framed"].as_u64()) {
        if row["type"] == "sudp" { return format!("上行帧 {up}<br>下行帧 {down}"); }
    }
    match (bytes["sent_plain"].as_u64(), bytes["received_plain"].as_u64()) {
        (Some(up), Some(down)) => format!("上行 {up}<br>下行 {down}"),
        _ => "—".into(),
    }
}
fn time(timestamp: &Value) -> String {
    timestamp.as_i64().and_then(|s| DateTime::<Utc>::from_timestamp(s, 0))
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_else(|| "—".into())
}
fn client_query(client: &str) -> String {
    format!("client={}", utf8_percent_encode(client, NON_ALPHANUMERIC))
}
fn user_query(user: &str) -> String {
    format!("user={}", utf8_percent_encode(user, NON_ALPHANUMERIC))
}
fn user_label(user: &str) -> String {
    if user.is_empty() { "未设置用户名".into() } else { escape(user) }
}
fn owner_history(client: &str, user: Option<&str>) -> String {
    let mut query = client_query(client);
    if let Some(user) = user { write!(query, "&amp;{}", user_query(user)).unwrap(); }
    query
}
fn link(section: usize, row: &Value, label: &str) -> String {
    format!("<a class=\"resource\" href=\"{}/{}\">{label}</a>", NAV[section].0, id(row))
}
fn section(view: View) -> usize {
    match view { View::Clients | View::Client(_) => 1,
        View::Mappings | View::Mapping(_) => 2, View::Connections | View::Connection(_) => 3,
        View::Events => 4 }
}
fn parse_path(path: &str) -> Option<View> {
    resources::view(path.strip_prefix("/ui/")?)
}

impl Filters {
    fn url(&self, path: &str, after: u64) -> String {
        let mut args = Vec::new();
        if let Some(p) = self.port { args.push(format!("port={p}")); }
        if let Some(client) = &self.client { args.push(client_query(client)); }
        if let Some(user) = &self.user { args.push(user_query(user)); }
        if let Some(local) = &self.local_name {
            args.push(format!("local_name={}", utf8_percent_encode(local, NON_ALPHANUMERIC)));
        }
        if let Some(mapping) = self.mapping { args.push(format!("mapping={mapping}")); }
        if path == "/ui/events" {
            if let Some(login) = self.login { args.push(format!("login={login}")); }
        }
        if self.withdrawn { args.push("withdrawn=1".into()); }
        if let Some(protocol) = &self.transport { args.push(format!("transport={}", escape(protocol))); }
        if after > 0 { args.push(format!("after={after}")); }
        if args.is_empty() { path.to_owned() } else { format!("{path}?{}",args.join("&amp;")) }
    }

    fn retain_user(&self, html: &mut String) {
        if let Some(user) = &self.user {
            write!(html, "<input type=\"hidden\" name=\"user\" value=\"{}\">", escape(user)).unwrap();
        }
    }

    fn client_input(&self, html: &mut String) {
        let client = escape(self.client.as_deref().unwrap_or_default());
        write!(html, r#"<label for="client">客户端 ID</label><input id="client" name="client" type="search" placeholder="精确匹配" value="{client}">"#).unwrap();
    }

    fn port_input(&self, html: &mut String) {
        write!(html, r#"<label for="port">入口端口</label><input id="port" name="port" type="number" min="1" max="65535" placeholder="端口号" value="{}">"#,
            self.port.map(|p| p.to_string()).unwrap_or_default()).unwrap();
    }

    fn local_input(&self, html: &mut String) {
        let name = escape(self.local_name.as_deref().unwrap_or_default());
        write!(html, r#"<label for="local_name">配置名</label><input id="local_name" name="local_name" type="search" placeholder="客户端映射名" value="{name}">"#).unwrap();
    }
}

fn document(code: StatusCode, body: String) -> Reply {
    let mut r = reply(code, Bytes::from(body));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    r
}

pub(super) fn page(uri: &Uri, state: &State, info: &Value, admin: bool) -> Reply {
    if uri.path() == "/ui/site.css" {
        let mut r = reply(StatusCode::OK, Bytes::from_static(include_bytes!("site.css")));
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/css; charset=utf-8"));
        r.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        return r;
    }
    let fallback = |code, msg: &str| document(code, format!("<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\"><title>查询未完成 · rfrp</title><p>{msg}</p><a href=\"/\">返回总览</a></html>"));
    let Some(view) = parse_path(uri.path()) else { return fallback(StatusCode::NOT_FOUND, "页面不存在"); };
    let Some(filters) = Filters::from_form(uri,view) else { return fallback(StatusCode::BAD_REQUEST, "查询参数无效"); };
    let frp = info["mode"] == "frp";
    if !frp && filters.transport.is_some() {
        return fallback(StatusCode::BAD_REQUEST, "传输筛选仅适用于 frp 模式");
    }
    if !frp && filters.local_name.is_some() {
        return fallback(StatusCode::BAD_REQUEST, "配置名筛选仅适用于 frp 模式");
    }
    let data = state.web_page(view, &filters, info);
    let current = section(view);
    let title = if data.missing { "记录已离线" } else {
        match view { View::Client(_) => "客户端详情", View::Mapping(_) => "映射详情",
            View::Connection(_) => "连接详情", _ => NAV[current].1 }
    };
    let mut html = format!("<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title} · rfrp</title><link rel=\"stylesheet\" href=\"/ui/site.css\"></head><body><a class=\"skip\" href=\"#main\">跳至内容</a><aside><a class=\"brand\" href=\"/\"><b>rfrp</b><span>网关控制台</span></a><nav aria-label=\"主导航\">");
    for (index,(href,label)) in NAV.iter().enumerate() {
        let active = if index == current { " aria-current=\"page\"" } else { "" };
        write!(html,"<a href=\"{href}\"{active}>{label}</a>").unwrap();
    }
    let mode = if info["mode"] == "native" { "原生模式" } else { "frp 兼容模式" };
    write!(html,"</nav><div class=\"instance\"><i></i>{mode}</div></aside><main id=\"main\"><header><div><p class=\"crumb\"><a href=\"/\">网关</a> / {}</p><h1>{title}</h1></div><a class=\"button\" href=\"{}\">刷新</a></header>",
           NAV[current].1, filters.url(uri.path(),filters.after)).unwrap();
    if let Some(user) = &filters.user {
        let clear = Filters { user: None, ..filters.clone() };
        let label = if !frp && user.is_empty() { "全局授权".to_owned() } else { format!("登录用户 {}", user_label(user)) };
        write!(html, "<p class=\"retention\">{label} · <a href=\"{}\">清除筛选</a></p>", clear.url(uri.path(), 0)).unwrap();
    }
    if data.missing {
        write!(html,"<section class=\"card empty\"><h2>当前记录已结束</h2><a href=\"{}\">返回{}列表</a></section>",NAV[current].0,NAV[current].1).unwrap();
    } else if view == View::Events {
        events(&mut html, &data, &filters, frp);
    } else {
        if matches!(view, View::Client(_) | View::Mapping(_) | View::Connection(_)) {
            details(&mut html, view, &data, frp, admin);
        }
        if !matches!(view, View::Connection(_)) { listing(&mut html,view,&data,uri.path(),&filters,frp); }
    }
    html.push_str("</main></body></html>");
    document(if data.missing { StatusCode::NOT_FOUND } else { StatusCode::OK }, html)
}


fn work_detail(html: &mut String, row: &Value) {
    let work = if let Some(live) = row.get("work_traffic") {
        let scope = if live["scope"] == "work_stream" { "多来源共享，按工作流 ID 去重" } else { "当前连接" };
        field(html, "工作流 ID", &format!("{}（{scope}）", live["work_id"]));
        let enabled = |key: &str| if live[key] == true { "开" } else { "关" };
        field(html, "工作流编码", &format!("压缩{}，加密{}", enabled("compression"), enabled("encryption")));
        live
    } else if let Some(closed) = row.get("closed_work_traffic") {
        field(html, "已关闭工作流", &format!("{} 条，限本次注册，含中断", closed["streams"]));
        closed
    } else {
        return;
    };
    field(html, "工作流计量范围", "提供端数据，含 UDP 报文封装，不含外层复用、传输层 TLS 及网络头");
    for (label, before, after) in [
        ("上行编码前 / 后", "sent_decoded", "sent_encoded"),
        ("下行编码前 / 后", "received_decoded", "received_encoded"),
    ] {
        field(html, label, &format!("{} / {} 字节", work[before], work[after]));
    }
}

fn backend_detail(html: &mut String, row: &Value, view: View, admin: bool) {
    let backend = &row["backend"];
    let datagram = matches!(row["type"].as_str(), Some("udp" | "sudp"));
    let label = match (datagram, view) {
        (true, View::Mapping(_)) => "最近工作连接的 UDP 目标",
        (true, _) if backend["scope"] == "source" => "当前来源的 UDP 目标",
        (true, _) => "共享工作连接的 UDP 目标",
        (false, View::Mapping(_)) => "最近后端拨号",
        _ => "本连接后端",
    };
    if row["type"] == "xtcp" {
        field(html, label, "直连由端点处理，网关不观测后端");
    } else if !admin {
        field(html, label, "未知（仅管理员可查看上报）");
    } else if backend.is_null() {
        field(html, label, "未知（未启用或客户端未提供）");
    } else if backend["status"] == "unreported" {
        field(html, label, if datagram { "尚未收到发送结果" } else { "尚未收到拨号结果" });
    } else {
        let value = match backend["error"].as_str() {
            Some("refused") => "连接被拒绝".to_owned(),
            Some("timeout") => "连接超时".to_owned(),
            Some("unreachable") => "目标不可达".to_owned(),
            Some("resolve_failed") => "目标解析失败".to_owned(),
            Some("bind_failed") => "本地绑定失败".to_owned(),
            Some("send_failed") => "数据报发送失败".to_owned(),
            Some(_) => "连接失败".to_owned(),
            None if datagram && backend["status"] == "connected" => format!("{}（已关联，未确认送达）", text(backend, "address")),
            None if datagram => format!("{}（已发送，未确认送达）", text(backend, "address")),
            None => format!("{}（已连接）", text(backend, "address")),
        };
        field(html, label, &value);
        field(html, "观测来源", "客户端上报");
        field(html, "收到报告 (UTC)", &time(&backend["received_unix"]));
    }
}

fn pool_usage(row: &Value) -> String {
    let policy = &row["pool_policy"];
    if !policy.is_object() { return "—".into(); }
    let idle = row["idle_work_connections"].as_u64().unwrap_or_default();
    let target = row["pool_count"].as_u64().unwrap_or_default();
    let mut value = format!("{idle} / {target}");
    if policy["pending"] == true {
        value.push_str("<small>等待客户端确认</small>");
    } else if policy["requested"].as_u64().is_some_and(|n| n > target) {
        value.push_str("<small>已达预热上限</small>");
    }
    value
}

fn details(html: &mut String, view: View, data: &Page, frp: bool, admin: bool) {
    let row = match view { View::Client(_) => data.client.as_ref(), View::Mapping(_) => data.mapping.as_ref(),
                           View::Connection(_) => data.connection.as_ref(), _ => None }.unwrap();
    html.push_str("<section class=\"card detail\"><h2>网关观测</h2><dl>");
    if let Some(c) = &data.client {
        let name = text(c,"client_id");
        let label = if matches!(view,View::Client(_)) { name } else { link(1,c,&name) };
        field(html,"客户端",&label);
        if let Some(counts) = c.get("registrations") {
            field(html, "映射注册通过 / 拒绝 / 撤销", &format!("{} / {} / {}",
                counts["accepted"], counts["rejected"], counts["withdrawn"]));
            let last = &counts["last_rejection"];
            if last.is_object() {
                field(html, "最近被拒的映射", &text(last, "name"));
                field(html, "最近拒绝原因", &text(last, "reason"));
                field(html, "拒绝时间 (UTC)", &time(&last["occurred_unix"]));
            }
        }
        if let Some(limit) = c["proxy_limit"].as_u64() {
            field(html, "会话映射用量", &format!("{} / {limit}", c["proxies_used"]));
            let ports = c["port_limit"].as_u64().map_or_else(|| "未设限".into(), |n| n.to_string());
            field(html, "TCP / UDP 端口配额", &format!("{} / {ports}", c["ports_used"]));
        }
        if let Some(udp) = c.get("udp") {
            let limit = c["udp_source_limit"].as_u64().map_or_else(|| "未设限".into(), |n| n.to_string());
            field(html, "会话 UDP 来源用量", &format!("{} / {limit}", udp["active_sources"]));
            field(html, "会话丢弃数据报", &udp["dropped_packets"].to_string());
        }
        if c["auth_method"].is_string() {
            if let Some(user) = c["user"].as_str() {
                field(html, "具名授权", &escape(user));
            } else {
                field(html, "授权方式", "全局授权");
            }
            field(html, "认证方式", &text(c, "auth_method"));
            if let Some(ports) = c["allow_ports"].as_array() {
                let mut list = ports.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
                if c["allow_ports_truncated"] == true { list.push_str(" …"); }
                field(html, "授权端口", if list.is_empty() { "无" } else { &list });
            }
        } else if let Some(user) = c["user"].as_str() {
            field(html, "登录用户", &format!("<a href=\"/ui/clients?{}\">{}</a>", user_query(user), user_label(user)));
        }
        if let Some(expiry) = c.get("certificate_expires_unix") {
            field(html, "客户端证书到期 (UTC)", &time(expiry));
        }
        if c["transport_protocol"].is_string() {
            field(html, "传输协议", &text(c, "transport_protocol"));
            if c["transport_protocol"] == "ssh" {
                field(html, "传输加密", "SSH");
                if c["ssh_auth"] == "publickey" {
                    field(html, "SSH 认证", "公钥");
                    field(html, "客户端签名算法", &text(c, "ssh_signature"));
                } else if c["ssh_auth"] == "token" {
                    field(html, "SSH 认证", "Token");
                }
            }
            for (key, title) in [("transport_tls", "传输层 TLS"), ("multiplexed", "连接复用")] {
                if let Some(value) = c[key].as_bool() {
                    field(html, title, if value { "启用" } else { "关闭" });
                }
            }
            field(html, "线路版本", &text(c, "wire_protocol"));
            if let Some(ka) = c.get("keepalive") {
                field(html, "Yamux 保活间隔", &format!("{} 秒", ka["interval_seconds"]));
                field(html, "探测发送 / 确认", &format!("{} / {}", ka["sent"], ka["acknowledged"]));
                let age = ka["last_ack_ms_ago"].as_u64()
                    .map_or_else(|| "尚未收到".into(), |ms| format!("{ms} 毫秒前"));
                field(html, "最近保活确认", &age);
                if let Some(ms) = ka["pending_ms"].as_u64() {
                    field(html, "等待保活确认", &format!("{ms} 毫秒"));
                }
            }
            if let Some(hb) = c.get("heartbeat") {
                let timeout = match (hb["started"].as_bool(), hb["timeout_seconds"].as_u64()) {
                    (Some(true), Some(n)) => format!("{n} 秒"),
                    (Some(true), None) => "未启用".into(),
                    _ => "正在初始化".into(),
                };
                field(html, "心跳超时", &timeout);
                field(html, "心跳通过 / 拒绝", &format!("{} / {}", hb["accepted"], hb["rejected"]));
                let age = hb["last_accepted_ms_ago"].as_u64()
                    .map_or_else(|| "尚未收到".into(), |age| format!("{age} 毫秒前"));
                field(html, "最近有效心跳", &age);
                if let Some(ms) = hb["remaining_ms"].as_u64() {
                    field(html, "心跳剩余时间", &format!("{ms} 毫秒"));
                }
            }
        }
    }
    if let Some(p) = &data.mapping {
        let name = text(p,"name");
        let label = if matches!(view,View::Mapping(_)) { name } else { link(2,p,&name) };
        field(html,"端口映射",&label);
        field(html,"入口端口",&port(p));
        if let Some(udp) = p.get("udp") {
            field(html, "映射 UDP 来源用量", &format!("{} / {}", udp["active_sources"], udp["source_limit"]));
            field(html, "数据报上限", &format!("{} 字节", udp["packet_limit"]));
            field(html, "过期来源", &udp["expired_sources"].to_string());
            field(html, "映射丢弃数据报", &udp["dropped_packets"].to_string());
            for (reason, label) in [("proxy_limit","映射来源已满"), ("session_limit","会话来源已满"),
                                    ("request_too_large","请求过大"), ("reply_too_large","回包过大"),
                                    ("unknown_source","回包无活跃来源"), ("address_mismatch","来源地址不符"),
                                    ("send_error","回包发送失败")] {
                field(html, label, &udp["drops"][reason].to_string());
            }
        }
    }
    if let Some(p) = row["port"].as_u64() {
        let url = Filters { port: Some(p as u16), ..Default::default() }.url("/ui/connections", 0);
        field(html, "按端口查询", &format!(r#"<a href="{url}">查看入口端口 {p} 的全部活动连接</a>"#));
    }
    if let Some(local) = row["local_name"].as_str() {
        let owner = Filters { local_name: Some(local.to_owned()),
            user: Some(row["user"].as_str().unwrap_or_default().to_owned()), ..Filters::default() };
        let history = owner.url("/ui/events", 0);
        let connections = owner.url("/ui/connections", 0);
        field(html, "客户端配置名", &escape(local));
        field(html, "同一用户的同名映射", &format!(r#"<a href="{history}">注册历史</a> · <a href="{connections}">活动连接</a>"#));
    }
    if (frp || (admin && row.get("backend").is_some())) && !matches!(view, View::Client(_)) {
        backend_detail(html, row, view, admin);
    }
    if frp { work_detail(html, row); }
    if let Some(mapping) = data.mapping.as_ref().map(id).or_else(|| row["mapping_id"].as_u64()) {
        field(html, "映射 ID", &mapping.to_string());
        field(html, "映射历史", &format!("<a href=\"/ui/events?mapping={mapping}\">查看本次注册与撤销</a>"));
    }
    if let Some(c) = &data.connection {
        if data.mapping.is_none() {
            if let Some(mapping_id) = c["mapping_id"].as_u64() {
                field(html, "原映射", &format!("{} #{}（已撤下）", text(c, "proxy"), mapping_id));
                field(html, "原入口端口", &port(c));
            }
        }
        field(html,"连接 ID",&id(c).to_string());
        if !frp {
            if let Some(flow) = resources::flow_id(c) {
                field(html, "日志关联 ID", flow);
            }
        }
        field(html,"访问者地址",&text(c,"peer"));
        if c["http_version"].is_string() {
            field(html, "访问协议", &text(c, "http_version"));
            field(html, "HTTP 类型", match c["http_kind"].as_str() {
                Some("connect") => "CONNECT",
                Some("upgrade") => "协议升级",
                Some("websocket") => "WebSocket（HTTP/2 扩展 CONNECT）",
                _ => "普通请求",
            });
        }
        match c["type"].as_str() {
            Some("http") if c["http_kind"] == "connect" =>
                field(html, "计量范围", "发往后端的 CONNECT 请求头、后端响应及隧道数据"),
            Some("http") if c["http_kind"] == "websocket" =>
                field(html, "计量范围", "后端 HTTP/1.1 升级握手和双向 WebSocket 帧"),
            Some("http") => field(html, "计量范围", "后端 HTTP 报文，含改写后的请求头及升级流量"),
            Some("https") => field(html, "计量范围", "透传的 TLS 数据，含握手"),
            Some("tcpmux") => field(html, "计量范围", "发往后端和后端返回的数据，含透传的 CONNECT 报文"),
            Some("sudp") => field(html, "计量范围", "提供端工作流的 UDP 帧，含保活及帧头"),
            Some("udp") => field(html, "计量范围", "该来源的 UDP 载荷"),
            _ => {}
        }
        for (key, label) in [
            ("sent_plain", "上行业务量（网关到内网）"),
            ("received_plain", "下行业务量（内网到网关）"),
            ("sent_framed", "上行帧总量（含帧头）"),
            ("received_framed", "下行帧总量（含帧头）"),
        ] {
            if let Some(bytes) = c["traffic"][key].as_u64() {
                field(html, label, &format!("{bytes} 字节"));
            }
        }
    }
    field(html,"会话 ID",&text(row,"run_id"));
    field(html,"建立时间 (UTC)",&time(&row["since_unix"]));
    if matches!(view, View::Client(_)) && row.get("prewarmed_connections").is_some() {
        let policy = &row["pool_policy"];
        if let Some(limit) = policy["limit"].as_u64() {
            let requested = policy["requested"].as_u64().map_or_else(|| "未收到请求".into(), |n| n.to_string());
            field(html, "客户端预热请求", &requested);
            field(html, "会话预热上限", &limit.to_string());
            if !frp {
                let state = if policy["pending"] == true { "等待客户端确认" }
                    else if policy["dynamic"] == true { "已启用" } else { "未启用" };
                field(html, "在线调整预热", state);
                if let Some(revision) = policy["revision"].as_u64() {
                    field(html, "预热策略版本", &revision.to_string());
                }
                if let Some(revision) = policy["limit_revision"].as_u64() {
                    field(html, "网关上限版本", &revision.to_string());
                }
            }
        }
        for (key, label) in [
            ("pool_count", "预热目标"),
            ("idle_work_connections", "空闲工作连接"),
            ("prewarmed_connections", "预热命中次数"),
            ("on_demand_connections", "按需请求次数"),
            ("pending_work_requests", "等待工作连接的请求"),
            ("fulfilled_work_requests", "等待后已分配次数"),
            ("timed_out_work_requests", "工作连接等待超时次数"),
            ("cancelled_work_requests", "工作连接等待取消次数"),
            ("rejected_work_connections", "工作连接拒绝次数"),
            ("stale_work_connections", "失效工作连接"),
        ] {
            if let Some(count) = row[key].as_u64() {
                field(html, label, &count.to_string());
            }
        }
    }
    if let Some(path) = row["private_path"].as_str() {
        field(html, "连接路径", match path { "relay" => "中转", "direct" => "直连", _ => "连接中" });
        field(html, "访问端压缩策略", &text(row, "access_compression"));
        if path == "relay" && row["provider_compression"].is_string() {
            field(html, "提供端压缩策略", &text(row, "provider_compression"));
        }
    } else if row["compression"].is_string() {
        field(html, "压缩策略", &text(row, "compression"));
    }
    if let Some(c) = row["compression_enabled"].as_bool().filter(|_| row["private_path"].is_null()) {
        field(html,"压缩",if c { "启用" } else { "关闭" });
    }
    if let Some(client) = row["client_id"].as_str().filter(|s| !s.is_empty()) {
        let user = data.client.as_ref().and_then(|c| c["user"].as_str()).or_else(|| row["user"].as_str());
        field(html, "历史事件", &format!("<a href=\"/ui/events?{}\">查看该客户端的事件</a>", owner_history(client, user)));
    }
    html.push_str("</dl></section>");
}

fn field(html: &mut String, label: &str, value: &str) {
    write!(html,"<div><dt>{label}</dt><dd>{value}</dd></div>").unwrap();
}

fn transport_filter(html: &mut String, filters: &Filters) {
    use crate::transport::Protocol::*;
    html.push_str("<label for=\"transport\">传输协议</label><select id=\"transport\" name=\"transport\"><option value=\"\">全部</option>");
    for protocol in [Tcp, WebSocket, Wss, Kcp, Quic, Virtual, Ssh] {
        let name = protocol.as_str();
        let selected = if filters.transport.as_deref() == Some(name) { " selected" } else { "" };
        write!(html, "<option value=\"{name}\"{selected}>{name}</option>").unwrap();
    }
    html.push_str("</select>");
}

fn listing(html: &mut String, view: View, data: &Page, path: &str, filters: &Filters, frp: bool) {
    let index = match view { View::Clients => 1, View::Mappings | View::Client(_) => 2, _ => 3 };
    let headers: &[&str] = match index {
        1 if frp => &["客户端","会话 ID","传输协议","线路版本","空闲 / 预热目标","连接时间 (UTC)"],
        1 => &["客户端","会话 ID","传输协议","空闲 / 预热目标","连接时间 (UTC)"],
        2 if !frp => &["映射名称","入口端口","类型","客户端","压缩策略"],
        2 => &["映射名称","入口端口","类型","客户端"],
        _ => &["连接 ID","访问者地址","所属映射","流量（字节）"],
    };
    write!(html,"<section class=\"card\"><div class=\"card-head\"><h2>{}</h2>",NAV[index].1).unwrap();
    if frp && view == View::Clients {
        html.push_str("<form method=\"get\" action=\"/ui/clients\">");
        filters.retain_user(html);
        transport_filter(html, filters);
        html.push_str("<button>查询</button></form>");
    } else if view == View::Mappings {
        html.push_str("<form method=\"get\" action=\"/ui/mappings\">");
        filters.retain_user(html);
        filters.client_input(html);
        if frp { filters.local_input(html); }
        filters.port_input(html);
        html.push_str("<button>查询</button></form>");
    } else if view == View::Connections {
        html.push_str(r#"<form method="get" action="/ui/connections">"#);
        filters.retain_user(html);
        if filters.withdrawn { html.push_str(r#"<input type="hidden" name="withdrawn" value="1">"#); }
        if let Some(id) = filters.mapping {
            write!(html, r#"<input type="hidden" name="mapping" value="{id}">"#).unwrap();
        }
        filters.client_input(html);
        if frp { filters.local_input(html); }
        filters.port_input(html);
        html.push_str("<button>查询</button></form>");
        let toggle = Filters { withdrawn: !filters.withdrawn, ..filters.clone() }.url(path, 0);
        if filters.withdrawn {
            write!(html, r#"<a class="button" href="{toggle}">显示全部状态</a>"#).unwrap();
        } else {
            write!(html, r#"<a class="button" href="{toggle}">仅看已撤销映射的连接</a>"#).unwrap();
        }
    }
    html.push_str("</div>");
    if view == View::Connections {
        if let Some(mapping) = filters.mapping {
            let clear = Filters { mapping: None, ..filters.clone() }.url(path, 0);
            let history = Filters { port: None, withdrawn: false, ..filters.clone() }.url("/ui/events", 0);
            write!(html, r#"<p class="retention">映射 #{mapping} · <a href="{history}">注册与撤销记录</a> · <a href="{clear}">全部映射</a></p>"#).unwrap();
        }
        if filters.withdrawn {
            html.push_str("<p class=\"retention\">仅列出原映射已撤销、仍在传输的连接。同名新映射使用不同的映射 ID。</p>");
        }
    }
    if index == 1 {
        html.push_str("<div class=\"scroll session-list\"><table><thead><tr>");
    } else {
        html.push_str("<div class=\"scroll\"><table><thead><tr>");
    }
    for label in headers { write!(html,"<th scope=\"col\">{label}</th>").unwrap(); }
    html.push_str("</tr></thead><tbody>");
    let items = data.list["items"].as_array().expect("registry list");
    for row in items {
        let cells = match index {
            1 if frp => {
                let mut label = link(1,row,&text(row,"client_id"));
                if let Some(user) = row["user"].as_str() {
                    let url = Filters { user: Some(user.to_owned()), ..filters.clone() }.url("/ui/clients", 0);
                    write!(label, "<small><a href=\"{url}\">{}</a></small>", user_label(user)).unwrap();
                }
                vec![label,text(row,"run_id"),text(row,"transport_protocol"),text(row,"wire_protocol"),pool_usage(row),time(&row["since_unix"])]
            }
            1 => vec![link(1,row,&text(row,"client_id")),text(row,"run_id"),text(row,"transport_protocol"),pool_usage(row),time(&row["since_unix"])],
            2 => {
                let mut label = link(2, row, &text(row, "name"));
                if let Some(local) = row["local_name"].as_str().filter(|&s| row["name"] != s) {
                    write!(label, "<small>配置名 {}</small>", escape(local)).unwrap();
                }
                let mut cells = vec![label, port(row), text(row,"type"), text(row,"client_id")];
                if !frp { cells.push(text(row, "compression")); }
                cells
            }
            _ => {
                let mut owner = text(row, "proxy");
                if let Some(mapping) = row["mapping_id"].as_u64() {
                    write!(owner, "<small>映射 #{mapping}</small>").unwrap();
                }
                if let Some(p) = row["port"].as_u64() {
                    write!(owner, "<small>入口端口 {p}</small>").unwrap();
                }
                if row["http_version"].is_string() {
                    write!(owner, "<small>{} · {}</small>", text(row, "http_version"), text(row, "http_kind")).unwrap();
                }
                vec![link(3,row,&format!("#{}",id(row))),text(row,"peer"),owner,traffic(row)]
            }
        };
        write!(html,"<tr data-id=\"{}\">",id(row)).unwrap();
        for (position, cell) in cells.into_iter().enumerate() {
            if index == 1 {
                write!(html,"<td data-label=\"{}\">{cell}</td>",headers[position]).unwrap();
            } else {
                write!(html,"<td>{cell}</td>").unwrap();
            }
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table></div>");
    if items.is_empty() { write!(html,"<p class=\"empty\">暂无符合条件的{}</p>",NAV[index].1).unwrap(); }
    footer(html, items.len(), &data.list, path, filters);
}

fn events(html: &mut String, data: &Page, filters: &Filters, frp: bool) {
    html.push_str("<section class=\"card events\"><div class=\"card-head\"><h2>客户端与映射</h2>");
    html.push_str("<form method=\"get\" action=\"/ui/events\">");
    filters.client_input(html);
    filters.retain_user(html);
    if let Some(login) = filters.login {
        write!(html, "<input type=\"hidden\" name=\"login\" value=\"{login}\">").unwrap();
    }
    if let Some(mapping) = filters.mapping {
        write!(html, "<input type=\"hidden\" name=\"mapping\" value=\"{mapping}\">").unwrap();
    }
    if frp && filters.transport.is_none() { filters.local_input(html); }
    if frp && filters.mapping.is_none() && filters.local_name.is_none() { transport_filter(html, filters); }
    html.push_str("<button>查询</button></form></div>");
    if let Some(login) = filters.login {
        let url = Filters { login: None, ..filters.clone() }.url("/ui/events", 0);
        write!(html, "<p class=\"retention\">登录 #{login} · <a href=\"{url}\">全部登录记录</a></p>").unwrap();
    }
    if let Some(mapping) = filters.mapping {
        let clear = Filters { mapping: None, ..filters.clone() };
        let url = clear.url("/ui/events", 0);
        let connections = filters.url("/ui/connections", 0);
        write!(html, "<p class=\"retention\">映射 #{mapping} · <a href=\"{url}\">全部映射</a> · <a href=\"{connections}\">查看本次映射的活动连接</a></p>").unwrap();
    }
    html.push_str("<p class=\"retention\">");
    if filters.transport.is_some() { html.push_str("按传输协议筛选时只显示客户端上下线。"); }
    html.push_str("最新事件在前。网关最多保留 1024 条记录，文本总量上限为 1 MiB，重启后清空。");
    if let Some(n) = data.list["discarded"].as_u64().filter(|n| *n > 0) {
        write!(html, "本次运行已淘汰 {n} 条早期记录。").unwrap();
    }
    html.push_str("</p><div class=\"scroll\"><table><thead><tr>\
        <th scope=\"col\">时间 (UTC) / 事件 ID</th><th scope=\"col\">事件</th>\
        <th scope=\"col\">客户端 / 会话 ID</th><th scope=\"col\">资源 / 资源 ID</th>\
        </tr></thead><tbody>");
    let items = data.list["items"].as_array().expect("event list");
    for row in items {
        let (action, style) = match row["event"].as_str() {
            Some("connected") => ("客户端上线", "added"),
            Some("disconnected") => ("客户端离线", "removed"),
            Some("registered") => ("映射注册", "added"),
            Some("withdrawn") => ("映射撤销", "removed"),
            _ => ("未知事件", "removed"),
        };
        let client_id = row["client_id"].as_str().unwrap_or_default();
        let name = text(row, "client_id");
        let client = if !client_id.is_empty() && filters.client.is_none() {
            let url = Filters { client: Some(client_id.into()), user: row["user"].as_str().map(str::to_owned),
                                ..filters.clone() }.url("/ui/events", 0);
            format!(r#"<a href="{url}">{name}</a>"#)
        } else { name };
        let mut client = client;
        if let Some(user) = row["user"].as_str() {
            let url = Filters { user: Some(user.to_owned()), ..filters.clone() }.url("/ui/events", 0);
            write!(client, "<small><a href=\"{url}\">{}</a></small>", user_label(user)).unwrap();
        }
        let resource = row["resource_id"].as_u64().expect("event has a resource ID");
        let target = if row["resource"] == "proxy" {
            let mut endpoint = text(row, "type");
            if let Some(p) = row["port"].as_u64() {
                write!(endpoint, " · {p}").unwrap();
            }
            let label = text(row, "name");
            let label = if filters.mapping.is_none() {
                format!("<a href=\"/ui/events?mapping={resource}\">{label}</a>")
            } else { label };
            format!("{label}<small>{endpoint} · 映射 #{resource}</small>")
        } else {
            format!("客户端 #{resource}")
        };
        let mut target = target;
        match row["disconnect_reason"].as_str() {
            Some("heartbeat_timeout") => target.push_str("<small>心跳超时</small>"),
            Some("session_replaced") => target.push_str("<small>会话被接替</small>"),
            Some("yamux_ack_timeout") => target.push_str("<small>Yamux 保活确认超时</small>"),
            Some("yamux_write_timeout") => target.push_str("<small>Yamux 保活写入超时</small>"),
            _ => {}
        }
        if let Some(protocol) = row["transport_protocol"].as_str() {
            if protocol == "ssh" {
                target.push_str("<small>ssh</small>");
            } else {
                write!(target, "<small>{} · {}</small>", escape(protocol), text(row,"wire_protocol")).unwrap();
            }
        }
        let event = id(row);
        write!(html, "<tr data-id=\"{event}\"><td>{}<small>#{event}</small></td>\
            <td><span class=\"action {style}\">{action}</span></td>\
            <td>{client}<small>{}</small></td><td>{target}</td></tr>",
            time(&row["occurred_unix"]), text(row,"run_id")).unwrap();
    }
    html.push_str("</tbody></table></div>");
    if items.is_empty() { html.push_str("<p class=\"empty\">暂无符合条件的历史事件</p>"); }
    footer(html, items.len(), &data.list, "/ui/events", filters);
}

fn footer(html: &mut String, count: usize, list: &Value, path: &str, filters: &Filters) {
    write!(html,"<footer><span>本页 {count} 条</span><div>").unwrap();
    if filters.after > 0 { write!(html,"<a href=\"{}\">首页</a>",filters.url(path,0)).unwrap(); }
    if let Some(after) = list["next_after"].as_u64() {
        write!(html,"<a rel=\"next\" href=\"{}\">下一页</a>",filters.url(path,after)).unwrap();
    }
    html.push_str("</div></footer></section>");
}

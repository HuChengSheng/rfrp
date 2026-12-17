//! Server-rendered views over live client observations only.
use super::{reply, Reply};
use crate::status::Status;
use http_body_util::Full;
use hyper::{body::Bytes, header::{self, HeaderValue}, StatusCode, Uri};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::Value;
use std::fmt::Write;

pub(super) const TYPES: [&str; 8] = ["tcp", "udp", "http", "https", "stcp", "sudp", "xtcp", "tcpmux"];
const PROXIES: &str = "/ui/proxies";
const PATHS: &str = "/ui/paths";
const DATAGRAMS: &str = "/ui/datagrams";

fn render_activity(activity: &rfrp_management::ConfigStatus, html: &mut String) {
    use rfrp_management::{ConfigReload, ConfigSave};
    if activity.save_attempts == 0 && activity.reload_attempts == 0 { return; }
    let (save, label) = match activity.save {
        ConfigSave::Saved => ("saved", "保存成功"),
        ConfigSave::MissingVersion => ("missing_version", "缺少文件版本，请先读取配置"),
        ConfigSave::Stale => ("stale", "文件已变更，请重新读取"),
        ConfigSave::Draining => ("draining", "客户端正在排空连接，未保存"),
        ConfigSave::Locked => ("locked", "其他进程正在保存"),
        ConfigSave::Failed => ("failed", "保存失败，请核对磁盘文件"),
        ConfigSave::None => ("none", "无记录"),
    };
    let (reload, result) = match activity.reload {
        ConfigReload::Accepted => ("accepted", format!("已接受版本 {}", activity.reload_revision.unwrap_or_default())),
        ConfigReload::Rejected => ("rejected", "重载失败，沿用原有路由".to_owned()),
        ConfigReload::None => ("none", "无记录".to_owned()),
    };
    let count = |n| if n == 0 { String::new() } else { format!("（第 {n} 次）") };
    let pending = if activity.pending_reload { " · 上次成功保存后尚未完成重载" } else { "" };
    write!(html, r#"<section class="operations" data-save="{save}" data-reload="{reload}"><strong>主配置操作</strong><span>最近保存　{label}{}</span><span>最近重载　{result}{}{pending}</span></section>"#,
           count(activity.save_attempts), count(activity.reload_attempts)).unwrap();
}

fn escape(input: &str) -> String {
    input.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        .replace('"', "&quot;").replace('\'', "&#39;")
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) if !s.is_empty() => escape(s),
        Value::Number(n) => n.to_string(),
        Value::Bool(true) => "是".into(),
        Value::Bool(false) => "否".into(),
        _ => "—".into(),
    }
}

fn encode(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

#[derive(Default)]
struct Filters {
    name: Option<String>,
    after: Option<String>,
    kind: Option<String>,
}

impl Filters {
    fn parse(uri: &Uri, paths: bool) -> Option<Self> {
        let mut f = Self::default();
        for part in uri.query().unwrap_or_default().split('&').filter(|s| !s.is_empty()) {
            let (key, raw) = part.split_once('=')?;
            if raw.split('%').skip(1).any(|p| {
                !p.as_bytes().get(..2).is_some_and(|b| b.iter().all(u8::is_ascii_hexdigit))
            }) { return None; }
            let raw = raw.replace('+', " ");
            let value = percent_decode_str(&raw).decode_utf8().ok()?.into_owned();
            match key {
                "name" if !value.is_empty() && f.name.is_none() => f.name = Some(value),
                "after" if !value.is_empty() && f.after.is_none() => f.after = Some(value),
                "type" if !paths && f.kind.is_none() && (value.is_empty() || TYPES.contains(&value.as_str())) => {
                    f.kind = Some(value);
                }
                _ => return None,
            }
        }
        if f.name.is_some() && (f.after.is_some() || f.kind.is_some()) { return None; }
        f.kind = f.kind.filter(|s| !s.is_empty());
        Some(f)
    }

    fn url(&self, base: &str, after: Option<&str>) -> String {
        let mut fields = Vec::new();
        if let Some(name) = &self.name { fields.push(format!("name={}", encode(name))); }
        if let Some(kind) = &self.kind { fields.push(format!("type={}", encode(kind))); }
        if let Some(cursor) = after { fields.push(format!("after={}", encode(cursor))); }
        if fields.is_empty() { base.into() } else { format!("{base}?{}", fields.join("&amp;")) }
    }
}

fn response(status: StatusCode, content: Bytes, mime: &'static str) -> Reply {
    let mut result = reply(status, "");
    *result.body_mut() = super::ManagementBody::Left(Full::new(content));
    let h = result.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; style-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    result
}

pub(super) fn page(uri: &Uri, status: &Status, activity: rfrp_management::ConfigStatus) -> Reply {
    let paths = match uri.path() {
        "/" | "/ui" | "/ui/" | PROXIES => false,
        PATHS | DATAGRAMS => true,
        "/ui/site.css" => return response(StatusCode::OK,
            Bytes::from_static(include_bytes!("site.css")), "text/css; charset=utf-8"),
        _ => return reply(StatusCode::NOT_FOUND, ""),
    };
    let Some(f) = Filters::parse(uri, paths) else {
        return reply(StatusCode::BAD_REQUEST, "invalid dashboard query");
    };
    let name = f.name.as_deref();
    let after = f.after.as_deref();
    let datagrams = uri.path() == DATAGRAMS;
    let data = if datagrams { status.datagrams(name, after) }
        else if paths { status.paths(name, after) }
        else { status.proxy_page(name, f.kind.as_deref(), after) };
    let rows = data["items"].as_array().expect("client status list");
    let missing = name.is_some() && rows.is_empty();
    let (base, section) = if datagrams { (DATAGRAMS, "SUDP 访问端") }
        else if paths { (PATHS, "XTCP 路径") } else { (PROXIES, "代理状态") };
    let title = match (missing, name.is_some(), paths) {
        (true, _, _) => "记录已离线",
        (_, false, _) => section,
        (_, true, true) if datagrams => "SUDP 访问端详情",
        (_, true, true) => "访问路径详情",
        (_, true, false) => "代理详情",
    };
    let mut html = format!(r##"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>{title} · rfrpc</title>
<link rel="stylesheet" href="/ui/site.css"></head><body>
<a class="skip" href="#main">跳至内容</a>
<aside><a class="brand" href="/"><b>rfrp</b><span>客户端控制台</span></a><nav aria-label="主导航">"##);
    for (link, label) in [(PROXIES, "代理状态"), (PATHS, "XTCP 路径"), (DATAGRAMS, "SUDP 访问端")] {
        let current = if link == base { " aria-current=\"page\"" } else { "" };
        write!(html, "<a href=\"{link}\"{current}>{label}</a>").unwrap();
    }
    let active = activity.applied_revision;
    let desired = activity.desired_revision;
    let state = if active == 0 { "等待会话" }
        else if desired != active { "路由应用中" }
        else if activity.pending_reload { "文件待重载，当前路由仍在运行" }
        else if activity.reload == rfrp_management::ConfigReload::Rejected { "重载失败，保留原路由" }
        else { "路由已应用" };
    write!(html, r#"</nav><p class="instance">frp 兼容模式 · 只读</p></aside>
<main id="main"><header><div><p class="crumb"><a href="{base}">{section}</a> / rfrpc</p>
<h1>{title}</h1></div><a class="button" href="{}">刷新</a></header>"#, f.url(base, after)).unwrap();
    if missing {
        write!(html, r#"<section class="panel empty">当前会话中未找到这条记录。<a href="{base}">返回列表</a></section>"#).unwrap();
    } else {
        if !paths && name.is_none() {
            html.push_str("<div class=\"metrics\">");
            for (key,label) in [("total","全部代理"), ("running","运行中"), ("warnings","需要关注")] {
                let zero = if data[key] == 0 { " data-zero" } else { "" };
                write!(html, r#"<div><span>{label}</span><strong data-count="{key}"{zero}>{}</strong></div>"#, data[key]).unwrap();
            }
            html.push_str("</div>");
        }
        write!(html, r#"<div class="revision" data-pending="{}"><span>{state}</span>目标路由版本 <b>{desired}</b>已应用版本 <b>{active}</b></div>"#, activity.pending_reload).unwrap();
        if !paths && name.is_none() {
            let session = status.session();
            let label = match session["phase"].as_str() {
                Some("online") => "在线",
                Some("connecting") => "连接中",
                Some("authenticating") => "登录中",
                Some("backoff") => "等待重试",
                Some("disconnected") => "已断开",
                Some("stopped") => "已停止",
                _ => "启动中",
            };
            write!(html, r#"<div class="revision" data-phase="{}"><span>控制会话 · {label}</span>登录 {} 次 · 成功重连 {} 次 · 登录前失败 {} 次"#,
                   text(&session["phase"]), session["successful_logins"], session["reconnects"], session["failed_attempts"]).unwrap();
            if let Some(ms) = session["retry_in_ms"].as_u64() {
                write!(html, " · 距重试 {ms} 毫秒").unwrap();
            }
            if let Some(version) = session["dns_revision"].as_u64() {
                let mode = if session["custom_dns"] == true { "自定义" } else { "系统" };
                write!(html, " · {mode} DNS 版本 <b data-dns-revision=\"{version}\">{version}</b>").unwrap();
            }
            if let Some(code) = session["last_failure"].as_str() {
                let reason = match code {
                    "transport" => "建立连接失败",
                    "login_timeout" => "登录超时",
                    "login_rejected" => "网关拒绝登录",
                    "heartbeat_timeout" => "心跳超时",
                    "heartbeat_rejected" => "网关拒绝心跳",
                    "session_ended" => "会话结束",
                    _ => "登录未完成",
                };
                write!(html, " · 最近一次异常为{reason}").unwrap();
            }
            html.push_str("</div>");
            if let Some(work) = session["work_credentials"].as_object() {
                write!(html, r#"<div class="revision" data-work-credentials><span>工作连接凭据</span>读取中 {} · 已获取 {} · 失败 {} · 重试 {} · 重试成功 {}</div>"#,
                       work["pending"], work["acquired"], work["failed"], work["retries"], work["recovered"]).unwrap();
            }
            if let Some(hb) = status.heartbeat()["heartbeat"].as_object() {
                html.push_str(r#"<div class="revision" data-heartbeat><span>应用心跳</span>"#);
                if let Some(seconds) = hb["interval_seconds"].as_u64() {
                    write!(html, "间隔 {seconds} 秒 · 发送 {} · 收到 {} · 凭据失败 {}",
                        hb["sent"], hb["received"], hb["auth_failures"]).unwrap();
                    if let Some(ms) = hb["remaining_ms"].as_u64() {
                        write!(html, " · 剩余 {ms} 毫秒").unwrap();
                    } else {
                        html.push_str(" · 未启用超时");
                    }
                } else {
                    html.push_str("未启用");
                }
                html.push_str("</div>");
            }
            if let Some(ka) = status.keepalive()["keepalive"].as_object() {
                let age = ka["last_ack_ms_ago"].as_u64()
                    .map_or_else(|| "尚未收到确认".into(), |ms| format!("上次确认于 {ms} 毫秒前"));
                write!(html, r#"<div class="revision"><span>Yamux 保活</span>间隔 {} 秒 · 发送 {} · 确认 {} · {age}"#,
                       ka["interval_seconds"], ka["sent"], ka["acknowledged"]).unwrap();
                if let Some(ms) = ka["pending_ms"].as_u64() {
                    write!(html, " · 等待确认 {ms} 毫秒").unwrap();
                }
                html.push_str("</div>");
            }
            render_activity(&activity, &mut html);
        }
        if name.is_some() {
            if datagrams { datagram_details(&mut html, &rows[0]); }
            else { details(&mut html, &rows[0], paths); }
            write!(html, r#"<a href="{base}">返回{section}</a>"#).unwrap();
        } else {
            listing(&mut html, &f, base, rows, data["next_after"].as_str());
        }
    }
    html.push_str("</main></body></html>");
    response(if missing { StatusCode::NOT_FOUND } else { StatusCode::OK },
        html.into(), "text/html; charset=utf-8")
}

fn phase(row: &Value) -> &'static str {
    match row["status"].as_str() {
        Some("new") if row["health"]["state"] == "pending" => "等待首次探测",
        Some("new") if row["health"]["state"] == "unhealthy" => "等待后端恢复",
        Some("running") if row["health"]["state"] == "degraded" => "运行中 · 探测告警",
        Some("running") if row["err"] != "" => "运行中 · 告警",
        Some("running") => "运行中",
        Some("start error") => "启动失败",
        Some("check failed") => "健康检查失败",
        Some("wait start") => "等待注册",
        _ => "待启动",
    }
}

fn listing(html: &mut String, f: &Filters, base: &str, rows: &[Value], next: Option<&str>) {
    let paths = base == PATHS;
    let datagrams = base == DATAGRAMS;
    let title = if datagrams { "SUDP 来源用量" } else if paths { "访问端路径" } else { "代理列表" };
    write!(html, r#"<section class="panel"><div class="panel-head"><h2>{title}</h2>"#).unwrap();
    if !paths && !datagrams {
        html.push_str(r#"<form method="get" action="/ui/proxies"><label for="type">类型</label>
<select id="type" name="type"><option value="">全部类型</option>"#);
        for ty in TYPES {
            let selected = if f.kind.as_deref() == Some(ty) { " selected" } else { "" };
            write!(html, "<option value=\"{ty}\"{selected}>{ty}</option>").unwrap();
        }
        html.push_str("</select><button>筛选</button></form>");
    }
    let headings = if datagrams { ["访问端", "本地端口", "状态", "目标代理", "来源 / 上限", "丢弃报文"] }
        else if paths { ["访问端", "协议", "直连隧道", "目标代理", "直连 / 回退", "失败次数"] }
        else { ["代理名称", "类型", "状态", "本地地址", "远程地址", "插件"] };
    html.push_str("</div><table><thead><tr>");
    for h in headings { write!(html, "<th scope=\"col\">{h}</th>").unwrap(); }
    html.push_str("</tr></thead><tbody>");
    for row in rows {
        let name = text(&row["name"]);
        let link = encode(row["name"].as_str().unwrap_or_default());
        let good = if datagrams { row["listening"] == true } else if paths { row["ready"] == true } else { phase(row) == "运行中" };
        let badge = if good { "good" } else { "attention" };
        let cells = if datagrams {
            let phase = if !good { "等待监听" } else if row["connected"] == true { "已连接" } else { "监听中" };
            [text(&row["bind_port"]), phase.into(), text(&row["target"]),
             format!("{} / {}", text(&row["active_sources"]), text(&row["source_limit"])), text(&row["dropped_packets"])]
        } else if paths {
            [text(&row["protocol"]), if good {"已就绪".to_owned()} else {"未就绪".to_owned()},
             text(&row["target"]), format!("{} / {}", text(&row["direct"]["active"]), text(&row["fallback"]["active"])),
             text(&row["failed"])]
        } else {
            [text(&row["type"]), phase(row).into(), text(&row["local_addr"]), text(&row["remote_addr"]), text(&row["plugin"])]
        };
        write!(html, r#"<tr data-name="{name}"><td><a href="{base}?name={link}">{name}</a></td>"#).unwrap();
        for (i, cell) in cells.iter().enumerate() {
            write!(html, "<td data-label=\"{}\">", headings[i+1]).unwrap();
            if i == 1 { write!(html, "<span class=\"{badge}\">{cell}</span>").unwrap(); }
            else { html.push_str(cell); }
            html.push_str("</td>");
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table>");
    if rows.is_empty() { html.push_str("<p class=\"empty\">当前没有符合条件的记录</p>"); }
    write!(html, "<footer>本页 {} 条<div>", rows.len()).unwrap();
    if f.after.is_some() { write!(html, "<a href=\"{}\">首页</a>", f.url(base,None)).unwrap(); }
    if let Some(cursor) = next {
        write!(html, "<a rel=\"next\" href=\"{}\">下一页</a>", f.url(base,Some(cursor))).unwrap();
    }
    html.push_str("</div></footer></section>");
}

fn field(html: &mut String, label: &str, key: &str, value: &Value) {
    write!(html, r#"<div><dt>{label}</dt><dd data-field="{key}">{}</dd></div>"#, text(value)).unwrap();
}

fn nat_details(html: &mut String, prefix: &str, sample: &Value) {
    if !sample.is_object() { return; }
    for (key, label) in [("nat_type","本端 NAT 类型"), ("behavior","本端映射变化"),
                         ("ports_difference","同一 IP 的端口差值"), ("regular_ports_change","端口变化规律"),
                         ("attempt","本次观测的协商序号"), ("revision","本次观测的 STUN 配置版本"),
                         ("stun.requests","本次发现的 STUN 请求数"),
                         ("stun.retransmissions","本次发现的 STUN 重传数")] {
        let pointer = format!("/{}", key.replace('.', "/"));
        field(html, label, &format!("{prefix}nat.{key}"), sample.pointer(&pointer).unwrap_or(&Value::Null));
    }
}

fn datagram_details(html: &mut String, row: &Value) {
    html.push_str("<section class=\"panel\"><dl>");
    for (key, label) in [("name","访问端"), ("target","目标代理"), ("bind_port","本地端口"),
                         ("listening","正在监听"), ("connected","工作连接已建立"), ("streams","累计工作连接"),
                         ("active_sources","活跃来源"), ("source_limit","访问端来源上限"),
                         ("session_sources","会话活跃来源"), ("session_limit","会话来源上限"),
                         ("packet_limit","数据报上限（字节）"), ("idle_seconds","来源空闲时间（秒）"),
                         ("sent_packets","已发请求"), ("received_packets","已转发回包"),
                         ("expired_sources","过期来源"), ("dropped_packets","丢弃报文")] {
        field(html, label, key, &row[key]);
    }
    html.push_str("</dl></section><section class=\"panel\"><div class=\"panel-head\"><h2>丢弃原因</h2></div><dl>");
    for (key,label) in [("visitor_limit","访问端来源已满"), ("session_limit","会话来源已满"),
                        ("request_too_large","请求过大"), ("reply_too_large","回包过大"),
                        ("unknown_source","回包无活跃来源"), ("address_mismatch","来源地址不符"),
                        ("no_capacity","访问连接已满"), ("open_error","工作连接建立失败"),
                        ("write_error","工作连接写入失败"), ("send_error","本地回包发送失败")] {
        field(html, label, &format!("drops.{key}"), &row["drops"][key]);
    }
    html.push_str("</dl></section>");
}

fn details(html: &mut String, row: &Value, paths: bool) {
    html.push_str("<section class=\"panel\"><dl>");
    field(html, if paths { "访问端" } else { "代理名称" }, "name", &row["name"]);
    if paths {
        for (key, label) in [("target","目标代理"), ("protocol","直连协议"),
                             ("fallback_visitor","下一个访问端"), ("fallback_kind","备用类型"),
                             ("fallback_target","回退代理"), ("fast_fallback","快速回退"),
                             ("server_first","等候后端首字节"),
                             ("relay_only","仅使用 STCP 中转"),
                             ("fallback_changes","备用访问端在线变更次数"),
                             ("stun_policy.revision","当前 STUN 配置版本"),
                             ("stun_policy.secondary","显式指定第二个 STUN 服务"),
                             ("stun_policy.retry","STUN 重试"),
                             ("last_stun_revision","上次发现使用的 STUN 配置版本"),
                             ("direct_timeout_ms","直连等待上限（毫秒）"), ("waiting","正在等待直连的请求"),
                             ("adaptive_fallback","自适应回退"), ("adaptive_limited","已缩短直连等待"),
                             ("caller_resets","选定路径前因本机连接错误取消的请求"),
                             ("policy_cancellations","因直连策略变更取消的等待请求"),
                             ("peer_timeout_seconds","直连超时设置（秒）"), ("disconnects","直连断开次数"),
                             ("last_disconnect","最近直连断开原因"),
                             ("ready","直连隧道就绪"), ("failed","业务流建立失败次数")] {
            field(html, label, key, row.pointer(&format!("/{}", key.replace('.', "/"))).unwrap_or(&Value::Null));
        }
        for (path, title) in [("direct","直连"), ("fallback","回退")] {
            for (key, label) in [("active","活动连接"),("opened","累计连接"),("sent_bytes","发送字节"),
                                 ("received_bytes","接收字节")] {
                field(html, &format!("{title}{label}"), &format!("{path}.{key}"), &row[path][key]);
            }
        }
        for (key,label) in [("path","最近路径"),("elapsed_ms","最近耗时（毫秒）"),("reason","最近原因")] {
            field(html, label, key, &row["last"][key]);
        }
        field(html, "最近回退原因", "last_fallback.reason", &row["last_fallback"]["reason"]);
        field(html, "最近转交是否指定仅中转", "last_fallback.relay_only", &row["last_fallback"]["relay_only"]);
        field(html, "最近回退是否等候后端首字节", "last_fallback.server_first", &row["last_fallback"]["server_first"]);
        field(html, "最近回退时的下一跳", "last_fallback.fallback_visitor", &row["last_fallback"]["fallback_visitor"]);
        field(html, "最近回退时的等待上限（毫秒）", "last_fallback.direct_timeout_ms", &row["last_fallback"]["direct_timeout_ms"]);
        field(html, "最近回退时的实际等待（毫秒）", "last_fallback.direct_wait_ms", &row["last_fallback"]["direct_wait_ms"]);
        field(html, "最近回退时的快速回退设置", "last_fallback.fast_fallback", &row["last_fallback"]["fast_fallback"]);
        field(html, "回退后通过 XTCP 的活动连接", "via_xtcp.active", &row["via_xtcp"]["active"]);
        field(html, "回退后通过 XTCP 的累计连接", "via_xtcp.opened", &row["via_xtcp"]["opened"]);
        for (key,label) in [("enabled","自动保持直连"), ("min_retry_interval","重试间隔（秒）"),
                            ("max_retries_an_hour","每小时补充次数"), ("available_retries","当前可用重试次数"),
                            ("background_attempts","后台协商次数"), ("background_retries","后台重试次数"),
                            ("last_trigger","最近协商来源"), ("next_in_ms","下次后台重试（毫秒）")] {
            field(html, label, &format!("keep_tunnel_open.{key}"), &row["keep_tunnel_open"][key]);
        }
        field(html, "固定对端地址", "peer_pinned", &row["peer_pinned"]);
        field(html, "学习对端端口", "peer_port_learning", &row["peer_port_learning"]);
        field(html, "frp 对端端口确认", "peer_challenge", &row["peer_challenge"]);
        field(html, "多端口监听", "multi_listen", &row["multi_listen"]);
        let negotiation = &row["negotiation"];
        nat_details(html, "", &row["nat"]);
        if let Some(ms) = negotiation["last"].get("kcp_startup_ms") {
            field(html, "KCP 启动耗时（含首次心跳确认，毫秒）", "negotiation.last.kcp_startup_ms", ms);
        }
        if let Some(stun) = negotiation["last"].get("stun") {
            if let Some(count) = stun.get("configured_pairs_tried") {
                field(html, "指定双 STUN 服务的尝试次数", "negotiation.last.stun.configured_pairs_tried", count);
            }
            for (key, label) in [("servers_tried","尝试的 STUN 主地址数"), ("requests","STUN 请求数"),
                                 ("retransmissions","STUN 重传次数")] {
                field(html, label, &format!("negotiation.last.stun.{key}"), &stun[key]);
            }
            if let Some(check) = stun["step_check"].as_str() {
                let message = match check {
                    "matched" => "连续步长一致",
                    "ineligible" => "无需第三次观测",
                    "duplicate_server" => "第三个服务地址重复",
                    "mismatch" => "连续步长不一致",
                    "unavailable" => "第三次观测失败",
                    _ => "未知",
                };
                field(html, "本端步长检查", "negotiation.last.stun.step_check", &Value::from(message));
            }
        }
        let source = match negotiation["last"]["port_source"].as_str() {
            Some("extra_listener") => "额外监听端口",
            Some("assisted") => "局域网辅助地址",
            Some("verified_source") => "已验证的来源端口",
            Some("frp_challenge") => "frp 应答确认的来源端口",
            Some("observed") => "STUN 观测端口",
            Some("predicted") => "根据连续观测推算",
            Some("predicted_step") => "三次 STUN 观测后推算",
            _ => "",
        };
        if !source.is_empty() {
            field(html, "最近端口来源", "negotiation.last.port_source", &Value::from(source));
        }
        let side = match negotiation["last"]["listener_side"].as_str() {
            Some("both") => "访问端和提供端",
            Some("local") => "仅访问端",
            Some("peer") => "仅提供端",
            _ => "",
        };
        if !side.is_empty() {
            field(html, "使用额外监听的一侧", "negotiation.last.listener_side", &Value::from(side));
        }
        for (key, label) in [("attempts","直连协商次数"),("successes","协商成功次数"),("failures","协商失败次数")] {
            field(html, label, &format!("negotiation.{key}"), &negotiation[key]);
        }
        for (key, label) in [("stage","最近协商阶段"),("mode","最近 NAT 模式"),
                             ("elapsed_ms","最近一次协商耗时（毫秒）"),("failure","最近一次协商的失败原因")] {
            field(html, label, &format!("negotiation.last.{key}"), &negotiation["last"][key]);
        }
    } else {
        for (key,label) in [("type","类型"),("status","运行状态"),("local_addr","本地地址"),
                            ("remote_addr","远程地址"),("plugin","插件"),("err","最近错误")] {
            field(html, label, key, &row[key]);
        }
        field(html, "配置来源", "source", &Value::from(if row["source"] == "store" { "Store" } else { "文件" }));
        if let Some(xtcp) = row.get("xtcp_provider") {
            html.push_str("</dl></section><section class=\"panel\"><div class=\"panel-head\"><h2>XTCP 提供端直连</h2></div><dl>");
            nat_details(html, "xtcp_provider.", &xtcp["nat"]);
            for (key,label) in [("negotiation.attempts","协商次数"),("negotiation.pending","正在协商"),
                    ("negotiation.peer_matches","UDP 对端确认次数"),("negotiation.failed","协商失败"),
                    ("negotiation.cancelled","协商取消"),("negotiation.last_failure","最近协商失败原因"),
                    ("stun_policy.revision","当前 STUN 配置版本"), ("stun_policy.retry","STUN 重试"),
                    ("stun_policy.secondary","显式指定第二个 STUN 服务"),
                    ("last_stun_revision","已使用的最新 STUN 配置版本"),
                    ("tunnels.quic.active","当前 QUIC 隧道"),("tunnels.kcp.active","当前 KCP 隧道"),
                    ("peer_timeout_seconds","提供端直连超时设置（秒）"), ("tunnels.closed","已关闭隧道"),
                    ("tunnels.timeouts","直连超时次数"), ("tunnels.last_close","最近隧道关闭原因"),
                    ("streams.active","当前业务流"),("streams.accepted","已接纳业务流"),
                    ("streams.two_way","累计双向有数据的业务流"),("streams.errors","业务流错误"),
                    ("streams.rejected","拒绝业务流"),("streams.received_bytes","从访问端读取（字节）"),
                    ("streams.sent_bytes","向访问端写入（字节）")] {
                let pointer = format!("/{}", key.replace('.', "/"));
                field(html, label, &format!("xtcp_provider.{key}"), xtcp.pointer(&pointer).unwrap_or(&Value::Null));
            }
        }
        if let Some(usage) = row.get("datagrams") {
            for (scope, title) in [("proxy","本代理"),("session","本会话")] {
                for (key, label) in [("active_sources","活跃 UDP 来源"), ("max_sources","来源上限"),
                                     ("queued_packets","排队报文"), ("max_queued_packets","队列报文上限"),
                                     ("queued_bytes","排队字节"), ("max_queued_bytes","队列字节上限")] {
                    field(html, &format!("{title}{label}"), &format!("datagrams.{scope}.{key}"), &usage[scope][key]);
                }
            }
            field(html, "提供端丢弃报文", "datagrams.dropped_packets", &usage["dropped_packets"]);
            for (key, label) in [("proxy_sources","代理来源已满"), ("session_sources","会话来源已满"),
                                 ("proxy_packets","代理队列报文已满"), ("session_packets","会话队列报文已满"),
                                 ("proxy_bytes","代理队列字节已满"), ("session_bytes","会话队列字节已满"),
                                 ("stream_sources","工作连接来源已满"), ("queue_full","内部队列不可用"),
                                 ("request_too_large","请求过大"), ("reply_too_large","回包过大"),
                                 ("invalid_source","无效来源"), ("backend_error","本地套接字错误")] {
                if usage["drops"][key].as_u64().is_some_and(|n| n > 0) {
                    field(html, label, &format!("datagrams.drops.{key}"), &usage["drops"][key]);
                }
            }
        }
        if let Some(pinned) = row.get("peer_pinned") {
            field(html, "固定对端地址", "peer_pinned", pinned);
            field(html, "学习对端端口", "peer_port_learning", &row["peer_port_learning"]);
            field(html, "frp 对端端口确认", "peer_challenge", &row["peer_challenge"]);
            field(html, "多端口监听", "multi_listen", &row["multi_listen"]);
        }
        if let Some(reg) = row.get("registration") {
            field(html, "已发起注册次数", "registration.attempts", &reg["attempts"]);
            field(html, "距下次重试（毫秒）", "registration.retry_in_ms", &reg["retry_in_ms"]);
        }
        if let Some(health) = row.get("health") {
            let summary = match health["state"].as_str() {
                Some("pending") => "等待首次探测",
                Some("healthy") => "健康",
                Some("degraded") => "最近探测失败，尚未达到撤销阈值",
                _ => "不可用",
            };
            field(html, "后端健康检查", "health.state", &Value::from(summary));
            for (key, label) in [
                ("type","探测方式"), ("last_result","最近结果"), ("http_status","HTTP 响应码"),
                ("redirects","HTTP 跳转次数"), ("cross_origin","曾跨来源跳转"),
                ("consecutive_failures","连续失败次数"), ("max_failed","连续失败阈值"),
                ("checks","已完成探测"), ("in_flight","正在探测"), ("timeout_seconds","超时（秒）"),
                ("interval_seconds","探测间隔（秒）"), ("last_duration_ms","上次耗时（毫秒）"),
                ("last_check_ms_ago","距上次完成（毫秒）"),
            ] {
                field(html, label, &format!("health.{key}"), &health[key]);
            }
        }
        if row["visitor_tls"].is_object() {
            field(html, "访客证书 SHA-256", "visitor_tls.sha256", &row["visitor_tls"]["sha256"]);
            field(html, "最近换证错误", "visitor_tls.reload_error", &row["visitor_tls"]["reload_error"]);
        }
        if let Some(stats) = row.get("tls2raw") {
            for (key, label) in [("handshake_ok","访客 TLS 握手成功"), ("handshake_failed","访客 TLS 握手失败"),
                                 ("handshake_timeout","访客 TLS 握手超时"), ("dial_ok","后端 TCP 连接成功"),
                                 ("dial_failed","后端 TCP 连接失败"), ("dial_timeout","后端 TCP 连接超时")] {
                field(html, label, &format!("tls2raw.{key}"), &stats[key]);
            }
        }
        if let Some(protocol) = row.get("backend_protocol") {
            field(html, "后端协议要求", "backend_protocol", protocol);
        }
        if let Some(ca) = row.get("forward_https_ca") {
            field(html, "正向代理 HTTPS 请求信任根（不含 CONNECT）", "forward_https_ca", ca);
        }
        if row["backend_tls"].is_object() {
            field(html, "已验证后端身份", "backend_tls.identity_verified", &row["backend_tls"]["identity_verified"]);
            if let Some(protocol) = row["backend_tls"].get("required_alpn") {
                field(html, "后端要求的 ALPN", "backend_tls.required_alpn", protocol);
            }
        }
    }
    html.push_str("</dl></section>");
}

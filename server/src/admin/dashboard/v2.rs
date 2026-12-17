use super::{client_order, text, today, ProxySnapshot, ProxyType, State};
use chrono::{Days, Local};
use hyper::StatusCode;
use serde_json::{json, Value};
use std::collections::BTreeMap;

type Query = BTreeMap<String, String>;
type ApiResult = Result<Value, (StatusCode, String)>;

fn param<'a>(query: &'a Query, key: &str) -> &'a str {
    query.get(key).map(String::as_str).unwrap_or("")
}

struct Page { number: usize, size: usize }

impl Page {
    fn parse(query: &Query) -> Result<Self, (StatusCode, String)> {
        let positive = |key, default| match param(query,key) {
            "" => Ok(default),
            raw => raw.parse::<isize>().ok().filter(|n| *n > 0)
                .ok_or_else(|| (StatusCode::BAD_REQUEST, format!("{key} must be a positive integer"))),
        };
        let number = positive("page",1)?;
        let size = positive("pageSize",50)?;
        if size > 200 { return Err((StatusCode::BAD_REQUEST, "pageSize must be between 1 and 200".into())); }
        if number.checked_mul(size).is_none() { return Err((StatusCode::BAD_REQUEST, "page is too large".into())); }
        Ok(Self { number: number as usize, size: size as usize })
    }

    fn project<T>(&self, rows: Vec<T>, project: impl Fn(T) -> Value) -> Value {
        self.render(rows.len(), rows.into_iter().skip(self.start()).take(self.size).map(project))
    }

    fn start(&self) -> usize { (self.number-1)*self.size }

    fn render(&self, total: usize, rows: impl Iterator<Item=Value>) -> Value {
        let mut result = json!({"total":total,"page":self.number,"pageSize":self.size});
        result["items"] = Value::Array(rows.collect());
        result
    }
}

struct Filters<'a> {
    user: Option<&'a String>,
    client: &'a str,
    online: Option<bool>,
    search: String,
}

impl<'a> Filters<'a> {
    fn parse(q: &'a Query) -> Result<Self, (StatusCode,String)> {
        let online = match param(q,"status").to_ascii_lowercase().as_str() {
            "" | "all" => None,
            "online" => Some(true),
            "offline" => Some(false),
            _ => return Err((StatusCode::BAD_REQUEST,"status must be one of all, online, offline".into())),
        };
        Ok(Self { user:q.get("user"), client:param(q,"clientID"), online, search:param(q,"q").to_lowercase() })
    }

    fn matches(&self, view: &Value, online: bool) -> bool {
        self.user.is_none_or(|u| u == text(view,"user")) &&
            (self.client.is_empty() || self.client == text(view,"clientID")) &&
            self.online.is_none_or(|wanted| wanted == online)
    }
}

fn system(state: &State, config: &Value) -> Value {
    let mut fields = state.web_info(config);
    let config = fields.as_object_mut().expect("server info object");
    let version = config.remove("version");
    let mut status = json!({});
    for key in ["totalTrafficIn","totalTrafficOut","curConns","clientCounts","proxyTypeCount"] {
        status[key] = config.remove(key).expect("server status field");
    }
    config.entry("allowPortsStr").or_insert_with(|| "".into());
    config.entry("tlsForce").or_insert_with(|| false.into());
    json!({"version":version, "config":config, "status":status})
}

fn users(state: &State, q: &Query) -> ApiResult {
    let page = Page::parse(q)?;
    let search = param(q,"q").to_lowercase();
    let r = state.inner.lock().unwrap();
    let h = r.dashboard.as_ref().expect("enabled dashboard");
    let mut counts = BTreeMap::<String,(usize,usize)>::new();
    for client in h.all_clients() { counts.entry(text(&client.view,"user").into()).or_default().0 += 1; }
    for (user, clients) in &h.owners {
        counts.entry(user.clone()).or_default().1 = clients.values().map(|owner| owner.names.len()).sum();
    }
    drop(r);
    let rows = counts.into_iter().filter(|(name,_)| name.to_lowercase().contains(&search)).collect();
    Ok(page.project(rows, |(user,(clients,proxies))| json!({"user":user,"clientCount":clients,"proxyCount":proxies})))
}

fn clients(state: &State, q: &Query) -> ApiResult {
    let page = Page::parse(q)?;
    let filter = Filters::parse(q)?;
    let run = param(q,"runID");
    let mut rows: Vec<_> = state.inner.lock().unwrap().dashboard.as_ref().expect("enabled dashboard")
        .all_clients().map(|c| c.view.clone()).collect();
    rows.retain(|v| {
        filter.matches(v,v["online"] == true) && (run.is_empty() || run == text(v,"runID")) &&
            (filter.search.is_empty() || ["key","user","clientID","runID","version","wireProtocol","hostname","clientIP"]
                .iter().any(|k| text(v,k).to_lowercase().contains(&filter.search)))
    });
    rows.sort_unstable_by(|a,b| client_order(a).cmp(&client_order(b)));
    Ok(page.project(rows, |row| (*row).clone()))
}

fn client_detail(state: &State, key: &str, query: &Query) -> ApiResult {
    let r = state.inner.lock().unwrap();
    let h = r.dashboard.as_ref().expect("enabled dashboard");
    let view = h.client(key, query.get("user")).map_err(|msg| (StatusCode::CONFLICT, msg.to_owned()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND,format!("client {key} not found")))?.view.clone();
    let (mappings, connections) = h.owners.get(text(&view,"user"))
        .and_then(|clients| clients.get(text(&view,"clientID")))
        .map_or((0,0), |owner| (owner.names.len(),owner.connections));
    drop(r);
    let mut v = (*view).clone();
    v["status"] = json!({"phase":if v["online"] == true { "online" } else { "offline" },
                         "curConns":connections,"proxyCount":mappings});
    Ok(v)
}

impl ProxySnapshot {
    fn matches_search(&self, search: &str) -> bool {
        search.is_empty() || self.kind.as_str().contains(search)
            || self.details.search.iter().any(|v| v.contains(search))
    }

    fn spec(&self) -> Value {
        let kind = self.kind.as_str();
        let conf = &self.details.view["conf"];
        let mut block = json!({});
        if !conf.is_null() {
            let t = &conf["transport"];
            block["transport"] = json!({"useEncryption":t["useEncryption"] == true,"useCompression":t["useCompression"] == true,
                "bandwidthLimit":self.details.bandwidth,"bandwidthLimitMode":t["bandwidthLimitMode"]});
            block["loadBalancer"] = json!({"group":conf["loadBalancer"]["group"]});
            for key in ["annotations","metadatas","remotePort","customDomains","subdomain","locations",
                        "hostHeaderRewrite","multiplexer","routeByHTTPUser"] {
                let v = &conf[key];
                if !v.is_null() && v.as_str() != Some("") && !v.as_array().is_some_and(Vec::is_empty) {
                    block[key] = v.clone();
                }
            }
        }
        json!({"type":kind,(kind):block})
    }

    fn v2_view(&self) -> Value {
        let v = &self.details.view;
        let [received,sent] = self.bytes;
        let mut status = json!({"phase":v["status"],"curConns":self.active,"todayTrafficIn":received,
                               "todayTrafficOut":sent,"lastStartAt":self.last_start});
        if let Some(last) = self.last_close { status["lastCloseAt"] = last.into(); }
        json!({"name":v["name"],"user":text(v,"user"),"clientID":text(v,"clientID"),"status":status,"spec":self.spec()})
    }
}

fn proxies(state: &State, q: &Query) -> ApiResult {
    let page = Page::parse(q)?;
    let filter = Filters::parse(q)?;
    let kind = param(q,"type").to_ascii_lowercase();
    if !kind.is_empty() && ProxyType::parse(&kind).is_err() {
        return Err((StatusCode::BAD_REQUEST,"type must be one of tcp, udp, http, https, tcpmux, stcp, xtcp, sudp".into()));
    }
    let r = state.inner.lock().unwrap();
    let h = r.dashboard.as_ref().expect("enabled dashboard");
    let day = today();
    // Both indexes are ordered by (type, name). Exact owner filters can be
    // limited to the client's retained names even across re-registration.
    let owned = filter.user.filter(|_| !filter.client.is_empty());
    let matches_kind = |ty: &str| kind.is_empty() || ty == kind;
    let mut total = 0;
    let mut rows = Vec::with_capacity(page.size);
    if let Some(user) = owned {
        if let Some(owner) = h.owners.get(user).and_then(|clients| clients.get(filter.client)) {
            for (ty,name) in &owner.names {
                if !matches_kind(ty) { continue; }
                let p = &h.proxies[name];
                if filter.online.is_some_and(|wanted| wanted != p.offline_since.is_none()) { continue; }
                if !filter.search.is_empty() || (total >= page.start() && rows.len() < page.size) {
                    rows.push(p.snapshot(day));
                }
                total += 1;
            }
        }
    } else if filter.user.is_none() && filter.client.is_empty() && filter.online.is_none() && filter.search.is_empty() {
        // The common unfiltered path only materializes the requested page.
        for (ty,names) in &h.by_kind {
            if !matches_kind(ty) { continue; }
            let offset = page.start().saturating_sub(total);
            total += names.len();
            if offset >= names.len() || rows.len() == page.size { continue; }
            rows.extend(names.iter().skip(offset).take(page.size - rows.len()).map(|name| h.proxies[name].snapshot(day)));
        }
    } else {
        // Capture each candidate once. Filtering JSON, folding case and
        // sorting happen outside the registry, even for a global search.
        rows.reserve(h.proxies.len());
        rows.extend(h.proxies.values().filter(|p| matches_kind(p.kind.as_str()))
            .map(|p| p.snapshot(day)));
        drop(r);
        rows.retain(|p| p.matches_search(&filter.search)
            && filter.matches(&p.details.view, p.details.view["status"] == "online"));
        // The map already supplies names in order. Stable sorting preserves
        // that order within each proxy type.
        if kind.is_empty() { rows.sort_by_key(|p| p.kind.as_str()); }
        return Ok(page.project(rows, |p| p.v2_view()));
    }
    drop(r);
    if !filter.search.is_empty() {
        rows.retain(|p| p.matches_search(&filter.search));
        return Ok(page.project(rows, |p| p.v2_view()));
    }
    Ok(page.render(total, rows.iter().map(ProxySnapshot::v2_view)))
}

fn traffic(name: &str, date: chrono::NaiveDate, buckets: [[u64;2];7]) -> Value {
    let history: Vec<_> = (0..7).rev().map(|age| {
        let d = date - Days::new(age);
        let [incoming,outgoing] = buckets[age as usize];
        json!({"date":d.to_string(),"trafficIn":incoming,"trafficOut":outgoing})
    }).collect();
    json!({"name":name,"unit":"bytes","granularity":"day","history":history})
}

fn path_value<'a>(raw: &'a str, label: &str) -> Result<std::borrow::Cow<'a,str>,(StatusCode,String)> {
    percent_encoding::percent_decode_str(raw).decode_utf8().map_err(|_| (StatusCode::BAD_REQUEST, format!("invalid {label}")))
}

pub(crate) fn read(state: &State, raw: &str, q: &Query, config: &Value) -> ApiResult {
    if raw == "system/info" { return Ok(system(state,config)); }
    // Split before unescaping: an encoded slash is part of the resource name.
    let segments: Vec<_> = raw.split('/').collect();
    match segments.as_slice() {
        ["users"] => users(state,q),
        ["clients"] => clients(state,q),
        ["clients",key] if !key.is_empty() => client_detail(state,&path_value(key,"client key")?, q),
        ["proxies"] => proxies(state,q),
        ["proxies",name] | ["proxies",name,"traffic"] if !name.is_empty() => {
            let name = path_value(name,"proxy name")?;
            let r = state.inner.lock().unwrap();
            let h = r.dashboard.as_ref().expect("enabled dashboard");
            let p = h.proxies.get(name.as_ref()).ok_or_else(|| (StatusCode::NOT_FOUND,"no proxy info found".into()))?;
            if segments.len() == 3 {
                let date = Local::now().date_naive();
                let buckets = p.traffic.window(i64::from(chrono::Datelike::num_days_from_ce(&date)));
                drop(r);
                return Ok(traffic(&name,date,buckets));
            }
            let row = p.snapshot(today());
            drop(r);
            Ok(row.v2_view())
        }
        _ => Err((StatusCode::NOT_FOUND,"unknown management route".into())),
    }
}

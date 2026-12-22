#[cfg(any(feature = "standalone", test))]
pub(crate) mod v2;
use super::{Kind, ProxyType, State};
use jiff::{civil::Date, tz::TimeZone, Timestamp, ZonedDateTime};
use serde_json::{json, Value};
use std::{cell::Cell, collections::{BTreeMap, BTreeSet, VecDeque}, net::SocketAddr,
          sync::{Arc, OnceLock}, time::Duration};
use tokio::time::Instant;

const OFFLINE_LIMIT: usize = 4096;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
const SWEEP_INTERVAL: Duration = Duration::from_secs(12 * 3600);

// Compare local calendar dates, independent of DST and the time of day.
fn day_number(date: Date) -> i64 {
    date.duration_since(Date::constant(1970, 1, 1)).as_hours() / 24
}

fn today() -> i64 { day_number(ZonedDateTime::now().date()) }

// Access is serialized by the registry mutex. Reads also advance the window.
struct Days {
    day: Cell<i64>,
    buckets: Cell<[[u64; 2]; 7]>,
}

impl Default for Days {
    fn default() -> Self { Self::new(today()) }
}

impl Days {
    fn new(day: i64) -> Self {
        Self { day: Cell::new(day), buckets: Cell::new([[0; 2]; 7]) }
    }

    fn rotate(&self, day: i64) {
        let elapsed = day - self.day.get();
        if elapsed <= 0 { return; }
        let shift = elapsed.min(7) as usize;
        let mut buckets = self.buckets.get();
        buckets.copy_within(0..7-shift, shift);
        buckets[..shift].fill([0; 2]);
        self.buckets.set(buckets);
        self.day.set(day);
    }

    fn add(&mut self, bytes: [u64; 2], day: i64) {
        self.rotate(day);
        for (value, extra) in self.buckets.get_mut()[0].iter_mut().zip(bytes) {
            *value = value.saturating_add(extra);
        }
    }

    fn window(&self, day: i64) -> [[u64; 2]; 7] {
        self.rotate(day);
        self.buckets.get()
    }

    fn get(&self, day: i64) -> [u64; 2] { self.window(day)[0] }
}

struct Client { id: u64, persistent: bool, view: Arc<Value> }

// Kept together so the configuration and its search fields are always
// replaced as a unit, including when an offline row sheds its configuration.
struct ProxyDetails {
    view: Value,
    bandwidth: String,
    search: Vec<Box<str>>,
}

impl ProxyDetails {
    fn new(view: Value, bandwidth: &str) -> Arc<Self> {
        let conf = &view["conf"];
        let mut search = Vec::with_capacity(6);
        let mut add = |s: &str| {
            if !s.is_empty() { search.push(s.to_lowercase().into_boxed_str()); }
        };
        for key in ["name", "user", "clientID", "status"] {
            add(text(&view, key));
        }
        if let Some(port) = conf["remotePort"].as_u64() {
            add(&port.to_string());
        }
        add(text(conf, "subdomain"));
        if let Some(domains) = conf["customDomains"].as_array() {
            for host in domains.iter().filter_map(Value::as_str) { add(host); }
        }
        Arc::new(Self { view, bandwidth: bandwidth.trim().to_owned(), search })
    }
}

struct Proxy {
    id: u64,
    series: u64,
    offline_since: Option<Instant>,
    kind: ProxyType,
    details: Arc<ProxyDetails>,
    traffic: Days,
    active: usize,
    last_start: i64,
    last_close: Option<i64>,
}

// Pin the version of the configuration seen with these counters. Large
// metadata maps are only copied when rendering a response after unlocking.
struct ProxySnapshot {
    kind: ProxyType,
    details: Arc<ProxyDetails>,
    bytes: [u64; 2],
    active: usize,
    last_start: i64,
    last_close: Option<i64>,
}

impl Proxy {
    fn snapshot(&self, day: i64) -> ProxySnapshot {
        ProxySnapshot {
            kind: self.kind, details: self.details.clone(), bytes: self.traffic.get(day),
            active: self.active, last_start: self.last_start, last_close: self.last_close,
        }
    }
}

#[derive(Default)]
struct Owner {
    // Include retained offline proxies, in the same order as the v2 list.
    names: BTreeSet<(&'static str, Arc<str>)>,
    connections: usize,
}

#[derive(Default)]
pub(super) struct History {
    // The upstream display key joins user and client ID with a dot. For a
    // fixed display key the exact user uniquely identifies the client ID.
    clients: BTreeMap<String, BTreeMap<String, Client>>,
    proxies: BTreeMap<Arc<str>, Proxy>,
    by_kind: BTreeMap<&'static str, BTreeSet<Arc<str>>>,
    // User names and client IDs may both contain dots. Keep these keys separate.
    owners: BTreeMap<String, BTreeMap<String, Owner>>,
    retired_clients: VecDeque<(String,String,u64)>,
    retired_proxies: VecDeque<(String,u64)>,
    observed_types: BTreeSet<&'static str>,
    traffic: Days,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str { value[key].as_str().unwrap_or("") }
fn client_order(v: &Value) -> (&str, &str, &str) { (text(v,"user"), text(v,"clientID"), text(v,"key")) }

fn stamp(now: i64) -> String {
    Timestamp::from_second(now)
        .map(|t| t.to_zoned_datetime(TimeZone::system()).strftime("%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

impl History {
    fn all_clients(&self) -> impl Iterator<Item = &Client> {
        self.clients.values().flat_map(|bucket| bucket.values())
    }

    fn client(&self, key: &str, user: Option<&String>) -> Result<Option<&Client>, &'static str> {
        let Some(bucket) = self.clients.get(key) else { return Ok(None) };
        if let Some(user) = user { return Ok(bucket.get(user)); }
        if bucket.len() > 1 { return Err("ambiguous client key, specify user"); }
        Ok(bucket.values().next())
    }

    fn remove_client(&mut self, key: &str, user: &str, id: u64) {
        let Some(bucket) = self.clients.get_mut(key) else { return };
        if bucket.get(user).is_some_and(|client| client.id == id) {
            bucket.remove(user);
            if bucket.is_empty() { self.clients.remove(key); }
        }
    }

    #[expect(clippy::too_many_arguments, reason = "history combines the assigned session identity and observed peer with the client's login fields")]
    pub(super) fn login(&mut self, id: u64, key: String, client: &str, run: &str, login: &Value, wire: &str, peer: SocketAddr) {
        let now = Timestamp::now().as_second();
        let user = text(login, "user");
        let first = self.clients.get(&key).and_then(|bucket| bucket.get(user))
            .and_then(|c| c.view["firstConnectedAt"].as_i64()).unwrap_or(now);
        let mut view = json!({"key":key,"user":text(login,"user"),"clientID":client,"runID":run,
            "hostname":text(login,"hostname"),"clientIP":peer.ip().to_string(),"wireProtocol":wire,
            "firstConnectedAt":first,"lastConnectedAt":now,"online":true});
        if !text(login,"version").is_empty() { view["version"] = login["version"].clone(); }
        self.clients.entry(key).or_default().insert(user.into(),
            Client { id, persistent: !text(login,"client_id").is_empty(), view: Arc::new(view) });
    }

    fn remove_proxy(&mut self, name: &str) -> Option<Proxy> {
        let (name, proxy) = self.proxies.remove_entry(name)?;
        let kind = proxy.kind.as_str();
        let names = self.by_kind.get_mut(kind).unwrap();
        names.remove(&name);
        if names.is_empty() { self.by_kind.remove(kind); }
        let user = text(&proxy.details.view,"user");
        let client = text(&proxy.details.view,"clientID");
        let clients = self.owners.get_mut(user).unwrap();
        let owner = clients.get_mut(client).unwrap();
        owner.names.remove(&(kind, name));
        owner.connections -= proxy.active;
        if owner.names.is_empty() { clients.remove(client); }
        if clients.is_empty() { self.owners.remove(user); }
        Some(proxy)
    }

    // Called for non-UDP flows under the registry lock. A delayed close
    // cannot affect a replacement owned by a different user or client.
    pub(super) fn connection(&mut self, name: &str, series: Option<u64>, opened: bool) {
        let Some(p) = self.proxies.get_mut(name).filter(|p| Some(p.series) == series) else { return };
        let owner = self.owners.get_mut(text(&p.details.view,"user")).unwrap()
            .get_mut(text(&p.details.view,"clientID")).unwrap();
        if opened {
            p.active += 1;
            owner.connections += 1;
        } else {
            p.active -= 1;
            owner.connections -= 1;
        }
    }

    #[expect(clippy::too_many_arguments, reason = "history pins the authenticated owner and assigned port independently of the proxy request")]
    pub(super) fn mapping(&mut self, id: u64, user: &str, client: &str, name: &str, port: Option<u16>, kind: ProxyType, req: &Value) -> u64 {
        self.observed_types.insert(kind.as_str());
        let now = Timestamp::now().as_second();
        let mut view = json!({"name":name,"status":"online","conf":proxy_conf(name,port,kind,req),
                             "lastStartTime":stamp(now),"lastCloseTime":""});
        if !user.is_empty() { view["user"] = user.into(); }
        view["clientID"] = client.into();
        let mut traffic = Days::default();
        let mut last_close = None;
        let mut series = id;
        let mut active = 0;
        if let Some(old) = self.remove_proxy(name).filter(|p| p.kind == kind) {
            if text(&old.details.view, "user") == user && text(&old.details.view, "clientID") == client {
                series = old.series;
                active = old.active;
            }
            traffic = old.traffic;
            last_close = old.last_close;
            view["lastCloseTime"] = old.details.view["lastCloseTime"].clone();
        }
        let name: Arc<str> = name.into();
        self.by_kind.entry(kind.as_str()).or_default().insert(name.clone());
        let owner = self.owners.entry(user.into()).or_default().entry(client.into()).or_default();
        owner.names.insert((kind.as_str(), name.clone()));
        owner.connections += active;
        self.proxies.insert(name, Proxy { id, series, offline_since:None, kind,
            details:ProxyDetails::new(view, text(req,"bandwidth_limit")),
            traffic, active, last_start:now, last_close });
        series
    }

    pub(super) fn closed(&mut self, kind: Kind, id: u64, row: &Value) {
        match kind {
            Kind::Session => {
                let key = text(row,"client_key");
                let user = text(row, "user");
                let Some(c) = self.clients.get_mut(key).and_then(|bucket| bucket.get_mut(user))
                    .filter(|c| c.id == id) else { return };
                if !c.persistent { self.remove_client(key, user, id); return; }
                let view = Arc::make_mut(&mut c.view);
                view["online"] = false.into();
                view["runID"] = "".into();
                view["disconnectedAt"] = Timestamp::now().as_second().into();
                self.retired_clients.push_back((key.into(),user.into(),id));
                if self.retired_clients.len() > OFFLINE_LIMIT {
                    let (key, user, old) = self.retired_clients.pop_front().unwrap();
                    self.remove_client(&key, &user, old);
                }
            }
            Kind::Proxy(_) => {
                let name = text(row,"name");
                let Some(p) = self.proxies.get_mut(name).filter(|p| p.id == id) else { return };
                // Avoid copying potentially large metadata on withdrawal.
                let mut view = Value::Object(p.details.view.as_object().unwrap().iter()
                    .filter(|(key, _)| key.as_str() != "conf")
                    .map(|(key, value)| (key.clone(), value.clone())).collect());
                view["conf"] = Value::Null;
                view["status"] = "offline".into();
                p.offline_since = Some(Instant::now());
                let now = Timestamp::now().as_second();
                p.last_close = Some(now);
                view["lastCloseTime"] = stamp(now).into();
                p.details = ProxyDetails::new(view, "");
                self.retired_proxies.push_back((name.into(),id));
                if self.retired_proxies.len() > OFFLINE_LIMIT {
                    let (key,old) = self.retired_proxies.pop_front().unwrap();
                    if self.proxies.get(key.as_str()).is_some_and(|p| p.id == old) { self.remove_proxy(&key); }
                }
            }
            Kind::Connection(_) => {}
        }
    }

    fn prune(&mut self, now: Instant, age: Duration) -> (usize, usize) {
        let total = self.proxies.len();
        // Only retained offline generations can expire. Ignore obsolete
        // retirement records for names already registered again.
        let mut retired = std::mem::take(&mut self.retired_proxies);
        retired.retain(|(key,id)| {
            let Some(end) = self.proxies.get(key.as_str()).filter(|p| p.id == *id)
                .and_then(|p| p.offline_since) else { return false };
            if now.saturating_duration_since(end) <= age { return true; }
            self.remove_proxy(key);
            false
        });
        self.retired_proxies = retired;
        (total - self.proxies.len(), total)
    }
}

fn proxy_conf(name: &str, port: Option<u16>, kind: ProxyType, req: &Value) -> Value {
    let mut conf = json!({"name":name,"type":kind.as_str(),"localIP":"127.0.0.1","plugin":null,"healthCheck":{"type":"","intervalSeconds":0},
                         "loadBalancer":{"group":text(req,"group")},"transport":{"bandwidthLimit":text(req,"bandwidth_limit"),"bandwidthLimitMode":"client"}});
    for (src,dst) in [("use_encryption","useEncryption"),("use_compression","useCompression")] {
        if req[src] == true { conf["transport"][dst] = true.into(); }
    }
    let mode = text(req,"bandwidth_limit_mode");
    // The v0.72.0 SUDP handler serializes the base struct by value, so
    // encoding/json does not call BandwidthQuantity's pointer marshaler.
    if kind == ProxyType::Sudp {
        conf["transport"]["bandwidthLimit"] = json!({});
        conf["plugin"] = json!({"type":"","ClientPluginOptions":null});
    }
    if !mode.is_empty() { conf["transport"]["bandwidthLimitMode"] = mode.into(); }
    for (src,dst) in [("annotations","annotations"),("metas","metadatas")] {
        if req[src].as_object().is_some_and(|m| !m.is_empty()) { conf[dst] = req[src].clone(); }
    }
    if matches!(kind, ProxyType::Tcp | ProxyType::Udp) { conf["remotePort"] = json!(port); }
    if matches!(kind, ProxyType::Http | ProxyType::Https | ProxyType::Tcpmux) {
        if req["custom_domains"].as_array().is_some_and(|v| !v.is_empty()) { conf["customDomains"] = req["custom_domains"].clone(); }
        if !text(req,"subdomain").is_empty() { conf["subdomain"] = req["subdomain"].clone(); }
    }
    if kind == ProxyType::Http {
        conf["locations"] = req["locations"].clone();
        conf["hostHeaderRewrite"] = text(req,"host_header_rewrite").into();
    }
    if kind == ProxyType::Tcpmux {
        conf["multiplexer"] = text(req,"multiplexer").into();
        conf["routeByHTTPUser"] = text(req,"route_by_http_user").into();
    }
    conf
}

impl State {
    pub(crate) fn traffic_meter(&self, name: &str, kind: ProxyType) -> Option<TrafficMeter> {
        let registry = self.inner.lock().unwrap();
        (registry.dashboard.is_some() || registry.prometheus.is_some()).then(|| TrafficMeter {
            state:self.clone(), name:Arc::from(name), kind, series:Arc::new(OnceLock::new())
        })
    }
    pub(crate) fn enable_dashboard(&self) { self.inner.lock().unwrap().dashboard = Some(History::default()); }

    pub(crate) fn prune_offline(&self, age: Duration) -> (usize, usize) {
        self.inner.lock().unwrap().dashboard.as_mut().expect("enabled dashboard").prune(Instant::now(), age)
    }

    pub(crate) async fn expire_offline(&self) {
        let mut timer = tokio::time::interval_at(Instant::now() + SWEEP_INTERVAL, SWEEP_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            self.prune_offline(RETENTION);
        }
    }

    pub(crate) fn web_client(&self, key: &str, user: Option<&String>) -> Result<Option<Value>, &'static str> {
        let r = self.inner.lock().unwrap();
        let Some(h) = &r.dashboard else { return Ok(None) };
        let view = h.client(key, user)?.map(|client| client.view.clone());
        drop(r);
        Ok(view.map(|v| (*v).clone()))
    }

    pub(crate) fn web_clients(&self, filters: &BTreeMap<String,String>) -> Option<Value> {
        let r = self.inner.lock().unwrap();
        let h = r.dashboard.as_ref()?;
        let mut rows: Vec<_> = h.all_clients().map(|c| c.view.clone()).collect();
        drop(r);
        let status = filters.get("status").map(|s| s.to_ascii_lowercase());
        rows.retain(|v| {
            for (q, field) in [("user","user"),("clientId","clientID"),("runId","runID")] {
                if filters.get(q).is_some_and(|s| !s.is_empty() && s != text(v,field)) { return false; }
            }
            match status.as_deref() {
                Some("online") => v["online"] == true,
                Some("offline") => v["online"] == false,
                _ => true,
            }
        });
        rows.sort_by(|a,b| client_order(a).cmp(&client_order(b)));
        Some(Value::Array(rows.into_iter().map(|v| (*v).clone()).collect()))
    }

    pub(crate) fn web_info(&self, cfg: &Value) -> Value {
        let r = self.inner.lock().unwrap();
        let h = r.dashboard.as_ref().expect("enabled dashboard");
        let bytes = h.traffic.get(today());
        let mut counts = BTreeMap::new();
        for ty in ProxyType::ALL {
            if h.observed_types.contains(ty.as_str()) { counts.insert(ty.as_str(),r.by_type[ty as usize].proxies); }
        }
        let clients = r.sessions.len();
        let active = r.connections.len()-r.by_type[ProxyType::Udp as usize].connections;
        drop(r);
        let mut out = json!({"version":cfg["compatVersion"],"subdomainHost":cfg["subDomainHost"],
            "totalTrafficIn":bytes[0],"totalTrafficOut":bytes[1],"clientCounts":clients,
            "curConns":active,"proxyTypeCount":counts});
        for key in ["bindPort","vhostHTTPPort","vhostHTTPSPort","tcpmuxHTTPConnectPort","kcpBindPort","quicBindPort",
                    "maxPoolCount","maxPortsPerClient","heartbeatTimeout"] { out[key] = cfg[key].clone(); }
        if cfg["tlsRequired"] == true { out["tlsForce"] = true.into(); }
        if !text(cfg,"allowPortsStr").is_empty() {
            out["allowPortsStr"] = cfg["allowPortsStr"].clone();
        }
        out
    }

    pub(crate) fn web_proxies(&self, typ: Option<&str>, name: Option<&str>) -> Option<Value> {
        let r = self.inner.lock().unwrap();
        let h = r.dashboard.as_ref()?;
        let day = today();
        let view = |p: ProxySnapshot| {
            let mut v = p.details.view.clone();
            v["todayTrafficIn"] = p.bytes[0].into();
            v["todayTrafficOut"] = p.bytes[1].into();
            v["curConns"] = p.active.into();
            v
        };
        let selected = |p: &Proxy| typ.is_none_or(|s| p.kind.as_str() == s);
        if let Some(name) = name {
            let p = h.proxies.get(name).filter(|p| selected(p))?.snapshot(day);
            drop(r);
            return Some(view(p));
        }
        let rows: Vec<_> = h.proxies.values().filter(|p| selected(p)).map(|p| p.snapshot(day)).collect();
        drop(r);
        let mut result = json!({});
        result["proxies"] = Value::Array(rows.into_iter().map(view).collect());
        Some(result)
    }

    pub(crate) fn web_traffic(&self, name: &str) -> Option<Value> {
        let r = self.inner.lock().unwrap();
        let data = &r.dashboard.as_ref()?.proxies.get(name)?.traffic;
        let day = today();
        let days = data.window(day);
        drop(r);
        Some(json!({"name":name, "trafficIn":days.iter().map(|v| v[0]).collect::<Vec<_>>(),
                    "trafficOut":days.iter().map(|v| v[1]).collect::<Vec<_>>()}))
    }
}

#[derive(Clone)]
pub(crate) struct TrafficMeter {
    state: State,
    kind: ProxyType,
    name: Arc<str>,
    series: Arc<OnceLock<u64>>,
}

impl TrafficMeter {
    pub(super) fn publish(&self, series: u64) {
        self.series.set(series).expect("mapping published once");
    }

    pub(crate) fn series(&self) -> Option<u64> { self.series.get().copied() }

    pub(crate) fn record(&self, incoming: u64, outgoing: u64) {
        self.record_bytes(Some(incoming),Some(outgoing));
    }

    pub(crate) fn record_bytes(&self, incoming: Option<u64>, outgoing: Option<u64>) {
        let mut r = self.state.inner.lock().unwrap();
        if let Some(exporter) = &mut r.prometheus {
            exporter.traffic(self.kind, &self.name, [incoming,outgoing]);
        }
        let Some(h) = r.dashboard.as_mut() else { return };
        let day = today();
        let bytes = [incoming.unwrap_or(0),outgoing.unwrap_or(0)];
        h.traffic.add(bytes, day);
        if let Some(p) = h.proxies.get_mut(self.name.as_ref()).filter(|p| Some(p.series) == self.series()) {
            p.traffic.add(bytes, day);
        }
    }
}

#[cfg(test)]
mod stats_lifecycle {
    use super::*;
    use crate::admin::Guard;

    #[test]
    fn traffic_buckets_advance_by_calendar_day_across_dst() {
        let zone = TimeZone::get("America/New_York").unwrap();
        for (month, day, hours) in [(3, 8, 23), (11, 1, 25)] {
            let date = Date::new(2026, month, day).unwrap();
            let start = date.at(0, 0, 0, 0).to_zoned_datetime(zone.clone()).unwrap();
            let next = start.tomorrow().unwrap();
            assert_eq!(next.timestamp().as_second() - start.timestamp().as_second(), hours * 3600);
            let mut buckets = Days::new(day_number(start.date()));
            buckets.add([12, 34], day_number(start.date()));
            let history = buckets.window(day_number(next.date()));
            assert_eq!(history[0], [0, 0]);
            assert_eq!(history[1], [12, 34]);
        }
    }

    fn mapping(state: &State, client: &str, name: &str) -> (Guard, TrafficMeter) {
        let meter = state.traffic_meter(name,ProxyType::Tcp).unwrap();
        let guard = state.mapping("run", &Arc::from(client), name, Some(6000), ProxyType::Tcp, &[], &[],
            None, "", &Value::Null, None, json!({}), &json!({}), "", Some(&meter));
        (guard, meter)
    }

    fn read(state: &State, path: &str, query: &[(&str,&str)]) -> Value {
        let params = query.iter().map(|&(k,v)| (k.to_owned(),v.to_owned())).collect();
        v2::read(state,path,&params,&Value::Null).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn retained_ownership_tracks_series_replacement_delayed_closes_and_prune() {
        let state = State::default();
        state.enable_dashboard();
        let addr = "127.0.0.1:6500".parse().unwrap();
        let client: Arc<str> = "shared".into();
        let session = |user: &str| state.frp_session(user,&client,1,5,
            &json!({"user":user,"client_id":"shared"}), Default::default(),None,addr,
            crate::transport::Ingress::stream(crate::transport::Protocol::Tcp,
                crate::transport::Security::Tls(None), true));
        let _a = session("alice");
        let _b = session("bob");
        let register = |user: &str, ty| {
            let meter = state.traffic_meter("service",ty).unwrap();
            let guard = state.mapping(user,&client,"service",Some(6000),ty,&[],&[],None,"",
                &Value::Null,None,Value::Null,&json!({}),user,Some(&meter));
            (guard,meter)
        };
        let counts = |user: &str| {
            let row = read(&state,&format!("clients/{user}.shared"),&[]);
            (row["status"]["proxyCount"].as_u64().unwrap(),row["status"]["curConns"].as_u64().unwrap())
        };
        let (a, meter) = register("alice", ProxyType::Tcp);
        let old_flow = state.typed_connection("alice",&client,"service",addr,ProxyType::Tcp,meter.series());
        assert_eq!(counts("alice"),(1,1));
        assert_eq!(counts("bob"),(0,0));
        drop(a);
        assert_eq!(counts("alice"),(1,1));
        let (same, resumed) = register("alice", ProxyType::Tcp);
        assert_eq!(meter.series(), resumed.series());
        assert_eq!(counts("alice"),(1,1));
        drop(same);
        let (b, new) = register("bob", ProxyType::Tcp);
        assert_ne!(meter.series(), new.series());
        let live = state.typed_connection("bob",&client,"service",addr,ProxyType::Tcp,new.series());
        drop(old_flow);
        assert_eq!(counts("alice"),(0,0));
        assert_eq!(counts("bob"),(1,1));
        assert_eq!(read(&state,"proxies/service",&[])["status"]["curConns"],1);
        drop((b,live));
        let (udp, udp_meter) = register("bob", ProxyType::Udp);
        let source = state.typed_connection("bob",&client,"service",addr,ProxyType::Udp,udp_meter.series());
        assert_eq!(counts("bob"),(1,0));
        assert_eq!(read(&state,"proxies",&[("type","tcp")])["total"],0);
        assert_eq!(read(&state,"proxies",&[("type","udp")])["total"],1);
        drop((source,udp));
        tokio::time::advance(Duration::from_nanos(1)).await;
        assert_eq!(state.prune_offline(Duration::ZERO),(1,1));
        assert_eq!(counts("bob"),(0,0));
        let r = state.inner.lock().unwrap();
        let h = r.dashboard.as_ref().unwrap();
        assert!(h.owners.is_empty() && h.by_kind.is_empty() && h.retired_proxies.is_empty());
    }

    #[test]
    fn ordered_pages_filter_owners_and_keep_a_consistent_snapshot() {
        let state = State::default();
        state.enable_dashboard();
        let mut active = Vec::new();
        for (name, user, kind) in [
            ("udp", "two", ProxyType::Udp), ("z", "one", ProxyType::Tcp),
            ("http", "one", ProxyType::Http), ("b", "one", ProxyType::Tcp),
            ("a", "two", ProxyType::Tcp),
        ] {
            active.push(state.mapping(user,&"shared".into(),name,Some(6000),kind,&[],&[],None,"",
                &Value::Null,None,json!({}),&json!({}),user,None));
        }
        let names = |q: &[(&str,&str)]| {
            let page = read(&state,"proxies",q);
            let items = page["items"].as_array().unwrap().iter().map(|v| v["name"].clone()).collect::<Vec<_>>();
            json!([page["total"],items])
        };
        assert_eq!(names(&[("pageSize","2")]),json!([5,["http","a"]]));
        assert_eq!(names(&[("pageSize","2"),("page","2")]),json!([5,["b","z"]]));
        assert_eq!(names(&[("pageSize","2"),("page","3")]),json!([5,["udp"]]));
        assert_eq!(names(&[("pageSize","2"),("page","4")]),json!([5,[]]));
        assert_eq!(names(&[("type","TCP"),("pageSize","2"),("page","2")]),json!([3,["z"]]));
        assert_eq!(names(&[("clientID","shared"),("user","one")]),json!([3,["http","b","z"]]));
        let snapshot = {
            let registry = state.inner.lock().unwrap();
            registry.dashboard.as_ref().unwrap().proxies["a"].snapshot(today())
        };
        drop(active.pop());
        assert_eq!(snapshot.details.view["status"],"online");
        assert_eq!(snapshot.details.view["conf"]["remotePort"],6000);
        assert_eq!(names(&[("status","offline"),("clientID","shared"),("user","two")]),json!([1,["a"]]));
        assert_eq!(names(&[("clientID","shared"),("user","two"),("q","6000")]),json!([1,["udp"]]));
        assert_eq!(names(&[("type","tcp"),("q","6000"),("pageSize","1"),("page","2")]),json!([2,["z"]]));
        assert_eq!(names(&[("user","one"),("q","HTTP")]),json!([1,["http"]]));
    }

    #[test]
    fn search_uses_only_current_visible_fields_without_matching_across_boundaries() {
        let state = State::default();
        state.enable_dashboard();
        let query = |needle: &str| read(&state, "proxies", &[("q", needle)])["total"].as_u64().unwrap();
        let register = |domain: &str| state.mapping(
            "session", &"alpha".into(), "FoO", Some(80), ProxyType::Http, &[], &[], None,
            "", &Value::Null, None, Value::Null,
            &json!({"custom_domains":[domain], "subdomain":"GrÜN", "metas":{"key":"private-value"}}),
            "bravo", None,
        );
        let first = register("Example.Org");
        for term in ["example.ORG", "FOO", "ALPHA", "brAvo", "GRÜn", "http", "onli"] {
            assert_eq!(query(term), 1, "{term}");
        }
        for term in ["private-value", "foobravo", "foo\0bravo", "offline", "80"] {
            assert_eq!(query(term), 0, "{term}");
        }
        drop(first);
        assert_eq!(query("example"), 0);
        assert_eq!(query("grün"), 0);
        assert_eq!(query("offline"), 1);
        let _second = register("other.test");
        assert_eq!(query("other"), 1);
        assert_eq!(query("example"), 0);
        assert_eq!(query("offline"), 0);
    }

    #[test]
    fn evicted_proxy_disappears_from_all_indexes_without_removing_its_replacement() {
        let mut history = History::default();
        let close = |h: &mut History, id: u64, name: &str| {
            h.mapping(id,"owner","old",name,Some(6000),ProxyType::Tcp,&Value::Null);
            h.closed(Kind::Proxy(ProxyType::Tcp),id,&json!({"name":name}));
        };
        close(&mut history, 1, "reuse");
        history.mapping(2,"owner","new","reuse",Some(6000),ProxyType::Udp,&Value::Null);
        for i in 0..=OFFLINE_LIMIT {
            close(&mut history, i as u64 + 3, &format!("p{i}"));
        }
        assert_eq!(history.owners["owner"]["new"].names.len(),1);
        assert_eq!(history.owners["owner"]["old"].names.len(),OFFLINE_LIMIT);
        assert_eq!(history.by_kind["tcp"].len(),OFFLINE_LIMIT);
        assert!(!history.proxies.contains_key("p0"));
        assert!(history.by_kind["udp"].contains("reuse"));
    }

    #[test]
    fn reads_rotate_an_idle_counter_and_clock_rollback_does_not_restore_expired_bytes() {
        let mut days = Days::new(100);
        days.add([3, 5], 100);
        days.add([7, 9], 102);
        assert_eq!(days.window(102)[..3], [[7,9],[0,0],[3,5]]);
        days.add([1, 2], 101);
        assert_eq!(days.get(101), [8,11]);
        assert_eq!(days.window(108)[6], [8,11]);
        assert_eq!(days.window(109), [[0;2];7]);
        assert_eq!(days.window(100), [[0;2];7]);
    }

    #[tokio::test(start_paused = true)]
    async fn sweep_runs_every_twelve_hours_and_expires_only_continuously_offline_mappings() {
        let state = State::default();
        state.enable_dashboard();
        let (live, _) = mapping(&state,"client","live");
        let (old, _) = mapping(&state,"client","old");
        let (back, _) = mapping(&state,"client","back");
        drop((old,back));
        let worker = tokio::spawn({ let state = state.clone(); async move { state.expire_offline().await } });
        tokio::task::yield_now().await;
        for _ in 0..14 {
            tokio::time::advance(SWEEP_INTERVAL).await;
            tokio::task::yield_now().await;
        }
        assert!(state.web_traffic("old").is_some(), "exactly seven days is within retention");
        let (back, _) = mapping(&state,"client","back");
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(state.web_traffic("old").is_some(), "wait for the next sweep");
        tokio::time::advance(SWEEP_INTERVAL - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(state.web_traffic("old").is_none());
        assert!(state.web_traffic("back").is_some() && state.web_traffic("live").is_some());
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        drop((back,live));
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_completion_counts_once_globally_and_only_in_its_original_series() {
        let state = State::default();
        state.enable_dashboard();
        let (initial, old_meter) = mapping(&state,"one","p");
        old_meter.record(11,19);
        drop(initial);
        let (same, same_meter) = mapping(&state,"one","p");
        assert_eq!(old_meter.series(),same_meter.series());
        old_meter.record(2,3);
        let active = state.typed_connection("run",&Arc::from("one"),"p","127.0.0.1:12345".parse().unwrap(),
                                            ProxyType::Tcp,old_meter.series());
        drop(same);
        let (other, other_meter) = mapping(&state,"two","p");
        assert_ne!(old_meter.series(),other_meter.series());
        assert_eq!(state.web_proxies(None,Some("p")).unwrap()["curConns"],0);
        old_meter.record(5,7);
        assert_eq!(state.web_traffic("p").unwrap()["trafficIn"][0],13);
        drop(other);
        tokio::time::advance(Duration::from_nanos(1)).await;
        assert_eq!(state.prune_offline(Duration::ZERO),(1,1));
        let (_new,new_meter) = mapping(&state,"two","p");
        other_meter.record(17,23);
        new_meter.record(1,2);
        assert_eq!(state.web_traffic("p").unwrap()["trafficIn"][0],1);
        assert_eq!(state.web_traffic("p").unwrap()["trafficOut"][0],2);
        let totals = state.web_info(&json!({}));
        assert_eq!(totals["totalTrafficIn"],36);
        assert_eq!(totals["totalTrafficOut"],54);
        drop(active);
    }
}

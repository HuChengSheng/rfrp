//! A registration owns its name and capacity while preparing the ingress.
//! Only the synchronous commit may create a management event or accept work.
use super::*;
use admin::ProxyType;
use crate::{http_policy::Policy, ports::Bound, tcp_group::Membership, vhost::GroupSpec};
use rfrp_config::compat::{BandwidthLimit, BandwidthLimitMode};
use serde::Deserialize;
use std::{collections::{BTreeMap, HashSet}, sync::Mutex};
use tokio::{net::UdpSocket, sync::OwnedSemaphorePermit, task::JoinHandle};

#[derive(Default, Clone)]
pub struct Names(Arc<Mutex<HashSet<String>>>);
struct Claim(Names, String);

impl Names {
    fn claim(&self, key: &str, limit: usize) -> Result<Claim> {
        // Reserve capacity and the unique name together, before any await.
        // A failed or cancelled registration drops its Claim automatically.
        let mut names = self.0.lock().unwrap();
        ensure!(names.len() < limit, Rejection::GatewayLimit(limit));
        ensure!(names.insert(key.into()), Rejection::NameConflict);
        Ok(Claim(self.clone(), key.into()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().remove(&self.1);
    }
}

struct Reservation {
    _port_slot: Option<OwnedSemaphorePermit>,
    _name: Claim,
}

enum Route {
    Group { _member: Membership },
    Web { _lease: crate::vhost::Lease },
    Private { _lease: crate::stcp::Lease },
}

pub(super) struct Resource {
    kind: ProxyType,
    route: Option<Route>,
    task: Option<JoinHandle<()>>,
    _alive: watch::Sender<()>,
    pub(super) active: admin::Guard,
    _close: Option<crate::plugins::CloseNotification>,
    // Other sessions may reuse the name only after the old registration is gone.
    _reservation: Reservation,
}

impl Resource {
    pub(super) fn begin_drain(&mut self) -> bool {
        if matches!(self.kind, ProxyType::Udp | ProxyType::Sudp | ProxyType::Xtcp) {
            return false;
        }
        self.route.take();
        self.active.mark_draining();
        true
    }

    pub(super) async fn withdraw(mut self) {
        // Wait for the socket before processing a queued same-port replacement.
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for Resource {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

struct Request<'a> {
    raw: &'a Value,
    name: &'a str,
    kind: ProxyType,
    group: &'a str,
    annotations: Option<BTreeMap<String, String>>,
    use_compression: bool,
    use_encryption: bool,
    bandwidth: BandwidthLimit,
    mode: BandwidthLimitMode,
}

struct WebRoute<'a> {
    port: u16,
    domains: Vec<String>,
    locations: Vec<String>,
    policy: Policy,
    group: Option<GroupSpec<'a>>,
    remote: String,
}

// No running tasks or published routes. Dropping a prepared socket or group
// membership rolls back the bind even when the registration future is cancelled.
enum Prepared<'a> {
    Tcp { ingress: Ingress, member: Option<Membership>, port: u16 },
    Udp(Bound<UdpSocket>),
    Private { secret: &'a str, allowed: Vec<String> },
    Web(Box<WebRoute<'a>>),
}

impl Proxies<'_> {
    pub(super) async fn register(&mut self, req: &Value) -> Result<String> {
        let _registration = self.lifecycle.as_ref().map(|l| l.enter()).transpose()?;
        let request = self.parse_request(req)?;
        let reservation = self.reserve(request.name, request.kind)?;
        let prepared = match &self.lifecycle {
            Some(lifecycle) => tokio::select! {
                biased;
                _ = lifecycle.draining.cancelled() => bail!("virtual identity is draining"),
                result = self.prepare(&request) => result?,
            },
            None => self.prepare(&request).await?,
        };
        // A bind can complete in the same poll as a drain. Check once more
        // before committing, with the registration still in the drain barrier.
        ensure!(!self.lifecycle.as_ref().is_some_and(|l| l.draining.is_cancelled()),
                "virtual identity is draining");
        self.commit(request, prepared, reservation)
    }

    fn parse_request<'a>(&self, req: &'a Value) -> Result<Request<'a>> {
        validate_metas(req)?;
        let annotations = Option::<BTreeMap<String, String>>::deserialize(&req["annotations"])
            .map_err(|_| anyhow::anyhow!("annotations must be a map of strings"))?;
        if let Some(annotations) = &annotations {
            rfrp_config::compat::validate_annotations(annotations)?;
        }
        let name = required_str(req, "proxy_name")?;
        if self.internal && !self.user.is_empty() {
            ensure!(name.strip_prefix(self.user).and_then(|s| s.strip_prefix('.'))
                .is_some_and(|suffix| !suffix.is_empty()), "virtual proxy must use the assigned user prefix");
        }
        self.cfg.log.debug(format_args!("registering proxy [{name}]"));
        // Legacy frpc can omit proxy_type for a TCP entry without an explicit type.
        let kind = match optional_string(req, "proxy_type")? {
            "" => ProxyType::Tcp,
            name => ProxyType::parse(name)?,
        };
        ensure!(name.len() <= 512, "proxy name exceeds 512 bytes");
        let flag = |field: &str| match req.get(field) {
            None | Some(Value::Null) => Ok(false),
            Some(value) => value.as_bool().with_context(|| format!("invalid {field}")),
        };
        let use_compression = flag("use_compression")?;
        let use_encryption = flag("use_encryption")?;
        let bandwidth = optional_string(req, "bandwidth_limit")?.parse::<BandwidthLimit>()?;
        let mode = optional_string(req, "bandwidth_limit_mode")?.parse::<BandwidthLimitMode>()?;
        let group = optional_string(req, "group")?;
        ensure!(
            group.is_empty() || matches!(kind, ProxyType::Tcp | ProxyType::Http | ProxyType::Https | ProxyType::Tcpmux),
            "load-balancing groups require a TCP, HTTP, HTTPS or TCPMUX proxy"
        );
        Ok(Request {
            raw: req, name, kind, group, annotations,
            use_compression, use_encryption, bandwidth, mode,
        })
    }

    fn reserve(&self, name: &str, kind: ProxyType) -> Result<Reservation> {
        let port_slot = if crate::ports::uses_port_quota(kind.as_str()) {
            self.port_slots.as_ref().map(|slots| slots.clone().try_acquire_owned()
                .map_err(|_| Rejection::PortLimit)).transpose()?
        } else { None };
        // Each control loop serializes its own registrations, including binds.
        let limit = self.cfg.proxy_limit_per_client();
        ensure!(self.entries.len() < limit, Rejection::SessionLimit(limit));
        let claim = self.names.claim(name, self.cfg.rfrp_max_proxies)?;
        Ok(Reservation { _port_slot: port_slot, _name: claim })
    }

    async fn prepare<'a>(&self, request: &Request<'a>) -> Result<Prepared<'a>> {
        let Request { raw: req, name, kind, group, .. } = *request;
        let policy = Policy::parse(req, kind.as_str())?;
        let subdomain = optional_string(req, "subdomain")?;
        ensure!(
            subdomain.is_empty() || matches!(kind, ProxyType::Http | ProxyType::Https | ProxyType::Tcpmux),
            "subdomain requires an HTTP, HTTPS or TCPMUX proxy"
        );
        let locations = Option::<Vec<String>>::deserialize(&req["locations"])?.unwrap_or_default();
        ensure!(locations.is_empty() || kind == ProxyType::Http, "locations requires an HTTP proxy");
        match kind {
            ProxyType::Ptcp | ProxyType::Pudp | ProxyType::Vnet => anyhow::bail!("private native services require native mode"),
            ProxyType::Stcp | ProxyType::Sudp | ProxyType::Xtcp => {
                let allowed = Option::<Vec<String>>::deserialize(&req["allow_users"])
                    .map_err(|_| anyhow::anyhow!("invalid allow_users"))?.unwrap_or_default();
                Ok(Prepared::Private { secret: optional_string(req, "sk")?, allowed })
            }
            ProxyType::Tcp | ProxyType::Udp => {
                let requested = req
                    .get("remote_port")
                    .map(|v| v.as_u64().context("invalid remote port"))
                    .transpose()?
                    .unwrap_or(0)
                    .try_into()?;
                if kind == ProxyType::Udp {
                    let socket = self.cfg.allow_ports.bind_udp(name, self.cfg.proxy_ip(), requested).await?;
                    Ok(Prepared::Udp(socket))
                } else if group.is_empty() {
                    let socket = self.cfg.allow_ports.bind(name, self.cfg.proxy_ip(), requested).await?;
                    Ok(Prepared::Tcp { port: socket.port(), ingress: Ingress::Exclusive(socket), member: None })
                } else {
                    let key = optional_string(req, "group_key")?;
                    let (member, ingress, port) = self.groups.join(self.cfg, name, group, key, requested).await?;
                    Ok(Prepared::Tcp { port, ingress, member: Some(member) })
                }
            }
            ProxyType::Http | ProxyType::Https | ProxyType::Tcpmux => {
                let route = self.prepare_web(request, subdomain, locations, policy)?;
                Ok(Prepared::Web(Box::new(route)))
            }
        }
    }

    fn prepare_web<'a>(&self, request: &Request<'a>, subdomain: &str,
                       mut locations: Vec<String>, policy: Policy) -> Result<WebRoute<'a>> {
        let Request { raw: req, name, kind, group, .. } = *request;
        let port = match kind {
            ProxyType::Tcpmux => {
                ensure!(optional_string(req, "multiplexer")? == "httpconnect",
                        "tcpmux requires multiplexer httpconnect");
                ensure!(self.cfg.tcpmux_port != 0, "tcpmuxHTTPConnectPort is disabled");
                self.cfg.tcpmux_port
            }
            _ => {
                let port = if kind == ProxyType::Https { self.cfg.https_port } else { self.cfg.http_mapping_port() };
                ensure!(port != 0, "vhost port is disabled");
                port
            }
        };
        let names = Option::<Vec<String>>::deserialize(&req["custom_domains"])
            .context("invalid custom_domains")?.unwrap_or_default();
        let domains = crate::vhost::registration_domains(
            &names,
            subdomain,
            &self.cfg.sub_domain_host,
        )?;
        if kind == ProxyType::Http {
            if let Some(tls) = &self.cfg.vhost_tls {
                ensure!(domains.iter().all(|d| tls.server_names.contains(d)),
                        "HTTP domain is not enabled by rfrpVhostTLS.serverNames");
            }
        }
        if locations.is_empty() {
            locations.push(String::new());
        }
        let group_spec = if group.is_empty() {
            None
        } else {
            let mut offered = names.into_iter().filter(|d| !d.is_empty()).chain(
                (!subdomain.is_empty())
                    .then(|| format!("{subdomain}.{}", self.cfg.sub_domain_host)),
            );
            let domain = offered.next().context("missing group domain")?;
            ensure!(offered.next().is_none(), "group params invalid");
            Some(crate::vhost::GroupSpec {
                name: group,
                key: optional_string(req, "group_key")?,
                domain,
            })
        };
        // Bound the expansion before allocating the list. The wire
        // response repeats every domain for every route location.
        ensure!(domains.len().saturating_mul(locations.len()) <= crate::vhost::MAX_ROUTE_COMBINATIONS,
                "too many domain/location combinations for one proxy");
        let remote = domains
            .iter()
            .map(|d| {
                if matches!(port, 80 | 443) {
                    d.clone()
                } else {
                    format!("{d}:{port}")
                }
            })
            .flat_map(|addr| std::iter::repeat_n(addr, locations.len()))
            .collect::<Vec<_>>()
            .join(",");
        if matches!(&self.pool.source, crate::work::Source::Frp(_)) {
            // A short request can expand past the v1/v2 reply limit.
            // Reject it before publishing even a single route.
            self.pool.format.frame(b'2', json!({"proxy_name":name, "remote_addr":remote}))
                .map_err(|_| Rejection::ResponseTooLarge)?;
        }
        Ok(WebRoute { port, domains, locations, policy, group: group_spec, remote })
    }

    fn commit(&mut self, request: Request<'_>, prepared: Prepared<'_>, reservation: Reservation) -> Result<String> {
        let Request { raw: req, name, kind, group, annotations, use_compression, use_encryption, bandwidth, mode } = request;
        let (owner, alive) = watch::channel(());
        let meter = self.pool.state.traffic_meter(name, kind);
        let registration = Arc::new(std::sync::OnceLock::new());
        let backend = (self.pool.reports.is_some() && req["rfrp_backend_v1"] == true
            && matches!(kind, ProxyType::Tcp | ProxyType::Http | ProxyType::Https | ProxyType::Tcpmux
                         | ProxyType::Stcp | ProxyType::Udp | ProxyType::Sudp))
            .then(|| Arc::new(admin::backends::Mapping::for_kind(kind)));
        let totals = (kind != ProxyType::Xtcp && matches!(self.pool.source, crate::work::Source::Frp(_)))
            .then(Arc::default);
        let dial = Dialer {
            totals: totals.clone(),
            backend: backend.clone(),
            registration: registration.clone(),
            meter: meter.clone(),
            use_compression,
            use_encryption,
            limiter: match mode {
                BandwidthLimitMode::Server => frp_wire::bandwidth::Limiter::new(bandwidth.bytes_per_second()),
                BandwidthLimitMode::Client => None,
            },
            pool: self.pool.clone(),
            name: name.into(),
            kind,
            alive,
        };
        let publish = |port, domains: &[String], locations: &[String], http_policy, udp| {
            let active = self.pool.state.mapping(
                &self.pool.run,
                &self.pool.client_id,
                name,
                port,
                kind,
                domains,
                if kind == ProxyType::Tcpmux { &[] } else { locations },
                http_policy,
                group,
                &req["metas"],
                annotations,
                json!({
                    "useCompression": use_compression,
                    "useEncryption": use_encryption,
                    "bandwidthLimit": bandwidth.as_str(),
                    "bandwidthLimitMode": mode.as_str(),
                    "bandwidthLimitBytesPerSecond": bandwidth.bytes_per_second(),
                }),
                req, self.user, meter.as_ref(),
            );
            if let Some(totals) = totals { active.observe_work(totals, backend, udp); }
            // Other sessions and vhost workers may already see the route.
            // This is the readiness signal they check before selecting it.
            registration.set(crate::work::Registration { id: active.id(), port })
                .expect("mapping published once");
            active
        };
        let tracker = self.lifecycle.as_ref().map(|l| &l.tasks);
        let (active, task, route, remote) = match prepared {
            Prepared::Tcp { ingress, member, port } => {
                let active = publish(Some(port), &[], &[], None, None);
                let accept = accept_tcp(ingress, dial, self.tcp.clone(), self.lifecycle.clone());
                let route = member.map(|m| Route::Group { _member: m });
                (active, Some(self.owner.listen(accept, tracker)), route, format!(":{port}"))
            }
            Prepared::Udp(socket) => {
                let port = socket.port();
                let counters = crate::udp::Mapping::new(
                    self.pool.state.udp_sources.clone(), self.udp_sources.clone(),
                    self.cfg.rfrp_max_udp_sources_per_proxy, self.cfg.rfrp_max_udp_sources_per_client,
                    self.cfg.udp_packet_size.min(self.pool.format.udp_limit()),
                );
                let active = publish(Some(port), &[], &[], None, Some(counters.clone()));
                let serve = crate::udp::serve(socket, dial, counters, self.cfg.log.clone());
                (active, Some(self.owner.listen(serve, tracker)), None, format!(":{port}"))
            }
            Prepared::Private { secret, allowed } => {
                let lease = self.private.register(dial, self.user, secret, allowed)?;
                let active = publish(None, &[], &[], None, None);
                (active, None, Some(Route::Private { _lease: lease }), String::new())
            }
            Prepared::Web(web) => {
                let WebRoute { port, domains, locations, policy, group, remote } = *web;
                let registry = if kind == ProxyType::Tcpmux { &self.connect_routes } else { &self.routes };
                let tls = kind == ProxyType::Https;
                let (lease, effective) = registry.register(tls, &domains, &locations, dial, policy, group)?;
                let summary = (!tls).then(|| effective.public_summary());
                let active = publish(Some(port), &domains, &locations, summary, None);
                (active, None, Some(Route::Web { _lease: lease }), remote)
            }
        };
        self.entries.insert(name.to_owned(), Resource {
            kind, active, route, task,
            _reservation: reservation,
            _alive: owner,
            _close: self.pool.hooks.as_ref().and_then(|hooks| hooks.on_close(name)),
        });
        self.cfg.log.info(format_args!("[{name}] registered {} proxy {remote}", kind.as_str()));
        Ok(remote)
    }
}

#[cfg(test)]
impl<'a> Proxies<'a> {
    pub(super) fn for_test(cfg: &'a Config, owner: &'a Arc<controls::Lease>) -> Self {
        Self {
            owner,
            internal: false,
            lifecycle: None,
            tcp: mpsc::channel(1).0,
            cfg,
            pool: Pool {
                reports: None,
                lifecycle: None,
                hooks: None,
                format: Default::default(),
                work_key: [0; 16],
                source: crate::work::Source::Frp(mpsc::channel(1).0),
                wait: Duration::from_secs(1),
                capacity: Arc::new(Semaphore::new(1)),
                state: admin::State::default(),
                run: "run".into(),
                client_id: "client".into(),
            },
            entries: HashMap::new(),
            port_slots: cfg.port_slots(),
            udp_sources: Arc::default(),
            names: Names::default(),
            routes: Routes::default(),
            connect_routes: Routes::default(),
            groups: Groups::default(),
            private: crate::stcp::Listeners::default(),
            user: "",
        }
    }
}

#[cfg(test)]
mod tests;

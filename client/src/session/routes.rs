use super::*;
use super::registrations::Registrations;

type ControlWriter = frp_wire::session::Writer<futures::io::WriteHalf<TransportStream>>;

pub(super) struct Active {
    pub(super) status: crate::status::Status,
    desired: Arc<Routes>,
    backends: Arc<SessionProxies>,
    generation: u64,
    monitors: HashMap<String, JoinSet<()>>,
    visitors: HashMap<String, visitor::Running>,
    capacity: Arc<tokio::sync::Semaphore>,
    sudp: Arc<crate::status::datagrams::Budget>,
    datagrams: Arc<crate::udp::Account>,
    events: mpsc::Sender<(String, u64, bool)>,
    http: Option<reqwest::Client>,
    pub(super) registrations: Registrations,
}

impl Active {
    pub(super) fn new(backends: Arc<SessionProxies>, events: mpsc::Sender<(String, u64, bool)>, config: &Config) -> Self {
        Self {
            desired: Arc::default(), backends, status: config.status.clone(), generation: 0, monitors: HashMap::new(),
            sudp: crate::status::datagrams::Budget::new(config.rfrp_max_sudp_sources_per_client, config.sudp_metrics.clone()),
            datagrams: crate::udp::Account::new(config.rfrp_datagram_limits),
            visitors: HashMap::new(), capacity: Arc::new(tokio::sync::Semaphore::new(capacity::ACTIVE_VISITORS)),
            events, http: None, registrations: Registrations::default(),
        }
    }

    pub(super) async fn register(&mut self, name: &str, writer: &mut ControlWriter) -> Result<()> {
        let backend = self.backends.get(name).context("missing backend for registration")?;
        self.registrations.check_capacity(name)?;
        let mut message = registration(name, &backend.proxy);
        if self.backends.reports.is_some() && backend.report {
            message["rfrp_backend_v1"] = true.into();
            // Optional diagnostics must not turn an otherwise valid frame into
            // an oversized registration.
            if backend.format.frame(b'p', message.clone()).is_err() {
                message.as_object_mut().unwrap().remove("rfrp_backend_v1");
            }
        }
        timeout(DIAL_TIMEOUT, writer.send(b'p', message)).await??;
        self.registrations.sent(name, tokio::time::Instant::now());
        self.status.update(name, "wait start", "", "", "", self.registrations.deadline(name));
        Ok(())
    }

    #[expect(clippy::too_many_arguments, reason = "route updates borrow session handles and the exclusive control writer only during apply")]
    pub(super) async fn apply(&mut self, next: Arc<Routes>, config: &Config, run_id: &str,
                              open: &Opener, nat: &xtcp::Control, format: Format, writer: &mut ControlWriter) -> Result<()> {
        let order = crate::config::visitor_order(&next.visitors)?;
        let dns_changed = !self.desired.plugin_dns.same_server(&next.plugin_dns);
        if dns_changed { self.http = None; }
        self.generation += 1;
        let mut fresh = HashMap::new();
        let mut start = Vec::new();
        let mut revoked = Vec::new();
        for (name, proxy) in &next.proxies {
            if let Some(identity) = proxy.plugin.as_ref().and_then(Plugin::visitor_identity) {
                if let Some(error) = &identity.reload_error {
                    config.log.warn(format_args!("[{name}] certificate reload failed: {error}; continuing with previous certificate"));
                }
            }
            if let Some(kind) = proxy.plugin.as_ref().and_then(Plugin::unverified_backend) {
                let prior = self.desired.proxies.get(name).and_then(|p| p.plugin.as_ref()).and_then(Plugin::unverified_backend);
                if prior != Some(kind) {
                    config.log.warn(format_args!("[{name}] {kind} backend TLS: identity unverified (frp v0.72.0)"));
                }
            }
            let report = self.backends.reports.is_some() && config.rfrp_report_backends.contains(&proxy.name)
                && matches!(proxy.kind.as_str(), "tcp" | "http" | "https" | "tcpmux" | "stcp" | "udp" | "sudp")
                && matches!(proxy.plugin, None | Some(Plugin::Tls2Raw { .. }));
            // UDP workers pin their destination and first-packet header for
            // the life of the work connection. These local-only options
            // never appear in NewProxy, even when reporting is disabled.
            let datagram = matches!(proxy.kind.as_str(), "udp" | "sudp");
            // Retire workers that keep a resolved address, and re-check
            // health before publishing the newly selected backend. HTTP
            // probes can also follow redirects to a different hostname.
            let named = proxy.local_ip.as_deref().is_some_and(|ip| ip.parse::<std::net::IpAddr>().is_err());
            let refresh = dns_changed && ((datagram && named)
                || proxy.probe.as_ref().is_some_and(|probe| named || probe.needs_http()));
            let prior = self.backends.get(name).filter(|b|
                !refresh && registration(name, &b.proxy) == registration(name, proxy) && b.proxy.probe == proxy.probe
                && (!datagram || b.proxy.transport.proxy_protocol_version == proxy.transport.proxy_protocol_version)
                && b.report == report && (!(report || datagram) || (b.proxy.local_ip == proxy.local_ip
                    && b.proxy.local_port == proxy.local_port && match (&b.proxy.plugin, &proxy.plugin) {
                        (None, None) => true,
                        (Some(Plugin::Tls2Raw { local_addr: a, .. }), Some(Plugin::Tls2Raw { local_addr: b, .. })) => a == b,
                        _ => false,
                    })));
            let datagrams = datagram.then(|| {
                prior.as_ref().and_then(|b| b.datagrams.clone()).unwrap_or_else(||
                    crate::udp::Budget::new(self.datagrams.clone(), proxy.rfrp_datagram_limits))
            });
            // Share counters across local updates of a live registration.
            // A new registration must never count the old work finishing.
            let tls2raw = matches!(proxy.plugin, Some(Plugin::Tls2Raw { .. })).then(||
                prior.as_ref().and_then(|b| b.tls2raw.clone()).unwrap_or_default());
            let registered = AtomicBool::new(prior.as_ref().is_some_and(|b| b.registered.load(Ordering::Acquire)));
            let (generation, available, limiter, retired) = if let Some(prior) = prior {
                // Local peer policy can change without any wire registration change.
                // Use the lifetime of the watch channel to distinguish A -> B -> A.
                let retired = if proxy.kind == "xtcp" && (prior.proxy.rfrp_peer_timeout != proxy.rfrp_peer_timeout ||
                    prior.proxy.nat_traversal.clone().unwrap_or_default()
                        != proxy.nat_traversal.clone().unwrap_or_default()) {
                    revoked.push(prior.retired.clone());
                    watch::channel(RouteState::Active).0
                } else {
                    prior.retired.clone()
                };
                (prior.generation, prior.available.clone(), prior.limiter.clone(), retired)
            } else {
                start.push(name.clone());
                let limiter = if proxy.transport.bandwidth_limit_mode == BandwidthLimitMode::Client {
                    Limiter::new(proxy.transport.bandwidth_limit.bytes_per_second())
                } else { None };
                (self.generation, Arc::new(AtomicBool::new(proxy.probe.is_none())), limiter, watch::channel(RouteState::Active).0)
            };
            fresh.insert(name.clone(), Arc::new(Backend { proxy: proxy.clone(), generation, available, registered,
                dns: next.plugin_dns.clone(),
                limiter, retired, report, format, datagrams, tls2raw }));
        }
        if next.draining {
            // Stop local admission before awaiting any control writes. A slow
            // gateway must not keep local listeners or direct backends open.
            for visitor in self.visitors.values() { visitor.stop_accepting(); }
            let backends = std::mem::take(&mut *self.backends.backends.write().unwrap());
            for old in backends.values() {
                let retain = old.proxy.kind == "xtcp" && !matches!(old.proxy.plugin, Some(Plugin::VirtualNet));
                old.retired.send_replace(if retain { RouteState::Draining } else { RouteState::Removed });
            }
        }
        // Withdraw all obsolete registrations before asking for ports/quota for replacements.
        for name in self.desired.proxies.keys() {
            if fresh.get(name).is_none_or(|b| b.generation == self.generation) {
                if let Some(old) = self.backends.get(name) { old.retired.send_replace(RouteState::Removed); }
                self.monitors.remove(name);
                self.registrations.cancel(name);
                timeout(DIAL_TIMEOUT, writer.send(b'c', json!({"proxy_name":name}))).await??;
            }
        }
        for backend in fresh.values() {
            if let Some(budget) = &backend.datagrams { budget.update(backend.proxy.rfrp_datagram_limits); }
        }
        let stun = nat.publish_stun(&next.stun, next.revision);
        self.status.apply(fresh.iter().map(|(name,b)|
            (name, b.proxy.as_ref(), b.generation, b.datagrams.clone(), b.tls2raw.clone())), stun);
        *self.backends.backends.write().unwrap() = fresh;
        for policy in revoked { policy.send_replace(RouteState::Removed); }
        for name in start {
            if let Some(probe) = &next.proxies[&name].probe {
                if probe.needs_http() && self.http.is_none() {
                    self.http = Some(next.plugin_dns.http(reqwest::Client::builder())
                        .redirect(reqwest::redirect::Policy::none())
                        .build().context("create HTTP probe client")?);
                }
                let mut monitor = JoinSet::new();
                monitor.spawn(probe.clone().run(
                    name.clone(), self.generation, next.plugin_dns.clone(), self.http.clone(),
                    self.status.health(&name, self.generation), self.events.clone(),
                ));
                self.monitors.insert(name, monitor);
            } else { self.register(&name, writer).await?; }
        }
        for name in self.desired.visitors.keys().filter(|name| !next.visitors.contains_key(*name)) {
            self.status.remove_visitor(name);
            if next.draining {
                if let Some(visitor) = self.visitors.get_mut(name) { visitor.wait_unbound().await; }
            } else if let Some(mut visitor) = self.visitors.remove(name) {
                visitor.shutdown().await;
            }
        }
        // An STCP destination is an immutable handle. Refresh every direct
        // reference to a replacement, without retiring unrelated XTCP streams
        // through the parent. A replaced XTCP still retires dependent handles.
        let mut replaced = std::collections::HashSet::new();
        let mut rewired = std::collections::HashSet::new();
        for &name in &order {
            let cfg = &next.visitors[name];
            if let (Some(old), Some(running)) = (self.desired.visitors.get(name), self.visitors.get(name)) {
                let successor_replaced = replaced.contains(cfg.fallback_to.as_str());
                let refresh_relay = successor_replaced
                    && self.desired.visitors.get(&cfg.fallback_to).is_some_and(|v| v.kind == "stcp")
                    && next.visitors.get(&cfg.fallback_to).is_some_and(|v| v.kind == "stcp");
                if running.can_rewire(old, cfg, refresh_relay) {
                    rewired.insert(name);
                    continue;
                }
                if !successor_replaced && (old == cfg || running.update_policy(old, cfg).await) {
                    continue;
                }
            }
            if let Some(mut visitor) = self.visitors.remove(name) {
                self.status.remove_visitor(name);
                visitor.shutdown().await;
            }
            replaced.insert(name);
        }
        // Release all obsolete listeners before reusing a local port.
        for name in order {
            let cfg = &next.visitors[name];
            let successor = self.visitors.get(&cfg.fallback_to);
            // Successors are installed first. Publish a single new edge and
            // revoke the old one before any new parent can point here.
            if rewired.contains(name) {
                self.visitors[name].rewire(cfg, successor, next.visitors.get(&cfg.fallback_to), &config.user);
                continue;
            }
            if !replaced.contains(name) { continue; }
            let running = visitor::start(config, &next, cfg, successor, run_id, open, nat, format,
                                         self.capacity.clone(), &self.backends, &self.sudp);
            self.visitors.insert(name.to_owned(), running);
        }
        if self.desired.revision != 0 {
            config.log.info(format_args!("applied route revision {} to control session {run_id}; proxy registrations are asynchronous", next.revision));
        }
        self.status.applied(&next);
        self.desired = next;
        Ok(())
    }
}

impl Drop for Active {
    fn drop(&mut self) { self.status.clear(); }
}

//! Gateway session engine shared by the CLI and in-process clients.
mod embedded;
pub use frp_wire::virtual_link;
pub use rfrp_native::session::SiteCertificates;
mod web_config;
pub use embedded::{virtual_pool, Users, DrainOutcome, Gateway, NativeGateway, Observer, PrivatePolicy, SharedRoutes, VirtualIncoming, VirtualLease, VirtualPool};
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "Embedded observers share the registry but have no management listeners."))]
mod admin;
#[cfg(feature = "standalone")]
mod dashboard;
#[cfg(feature = "standalone")]
mod dash;
#[cfg(feature = "standalone")]
mod cli;
#[cfg(feature = "standalone")]
mod bootstrap;
mod config;
mod plugins;
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "Only standalone management lists the configured ranges and their usage."))]
mod ports;
mod quic;
mod kcp;
mod session;
mod shared_port;
mod stcp;
mod tcp_group;
mod tcpmux;
mod udp;
mod vhost;
use frp_wire::http_policy;
mod work;
mod transport;
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "Only the standalone management interface initiates key rotation."))]
mod tls_rotation;
mod xtcp;

use anyhow::{Context, Result};
use config::Config;
use futures::FutureExt;
#[cfg(any(feature = "standalone", test))]
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use std::io;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_util::compat::TokioAsyncReadCompatExt;

const VERSION: &str = rfrp_config::FRP_TARGET;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SESSIONS: usize = 256;

#[cfg(feature = "standalone")]
#[derive(Clone)]
pub(crate) struct GrantReloader {
    grants: rfrp_native::session::GrantReloader,
    log: rfrp_config::logging::Log,
    events: rfrp_native::diagnostics::Logger,
}

#[cfg(feature = "standalone")]
impl GrantReloader {
    fn reload_event(&self, event: &'static str, result: &Result<serde_json::Value>) {
        use rfrp_native::diagnostics::Fields;
        match result {
            Ok(data) => self.events.info(event, Fields {
                revision: data["revision"].as_u64(), code: Some("applied"), ..Fields::default()
            }),
            Err(_) => self.events.warn(event, Fields::code("rejected_or_incomplete")),
        }
    }

    async fn reload_tls(&self, reconnect: bool, expected: Option<&str>) -> Result<serde_json::Value> {
        let result = self.grants.reload_tls(reconnect, expected).await;
        self.reload_event("tls_reload", &result);
        match &result {
            Ok(data) => self.log.info(format_args!(
                "native TLS revision={} changed={} reconnect={} clientCaCount={} retiredSessions={}",
                data["revision"], data["changed"], data["reconnect"], data["clientCaCount"], data["retiredSessions"])),
            Err(_) => self.log.warn(format_args!("native TLS reload failed or incomplete")),
        }
        result
    }

    fn summary(&self) -> (u64, usize) {
        self.grants.summary()
    }

    async fn preview(&self) -> Result<serde_json::Value> {
        self.grants.preview().await
    }

    async fn reload(&self) -> Result<serde_json::Value> {
        self.record(self.grants.reload().await)
    }

    async fn apply_preview(&self, id: &str) -> Result<serde_json::Value> {
        self.record(self.grants.apply_preview(id).await)
    }

    fn record(&self, result: Result<serde_json::Value>) -> Result<serde_json::Value> {
        self.reload_event("grants_reload", &result);
        // Use the bounded writer. A blocked console must not stall revocation
        // or relay tasks, and configuration contents never enter the log.
        match &result {
            Ok(summary) => self.log.info(format_args!(
                "native grants applied revision={} authorizedAgents={} added={} removed={} changed={} retiredSessions={}",
                summary["revision"], summary["authorizedAgents"], summary["added"], summary["removed"],
                summary["changed"], summary["retiredSessions"],
            )),
            Err(_) => {
                let (revision, count) = self.summary();
                self.log.warn(format_args!("native grants reload failed or incomplete revision={revision} authorizedAgents={count}"));
            }
        }
        result
    }
}

#[cfg(feature = "standalone")]
#[cfg(unix)]
async fn shutdown_signal() -> io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = term.recv() => Ok(()),
    }
}

#[cfg(feature = "standalone")]
#[cfg(not(unix))]
async fn shutdown_signal() -> io::Result<()> {
    tokio::signal::ctrl_c().await
}

async fn accept_tcp(listener: &TcpListener, log: &rfrp_config::logging::Log) -> io::Result<(TcpStream, std::net::SocketAddr)> {
    let mut delay = Duration::from_millis(10);
    loop {
        match listener.accept().await {
            Ok(connection) => return Ok(connection),
            Err(error) if matches!(error.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported | io::ErrorKind::NotConnected) => return Err(error),
            Err(error) => {
                log.warn(format_args!("TCP accept failed: {error}, retrying in {delay:?}"));
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
}

async fn handle(
    mut socket: TcpStream, acceptor: TlsAcceptor, cfg: Arc<Config>,
    services: session::Services, admission: tokio::sync::OwnedSemaphorePermit, capacity: Arc<Semaphore>,
    shared: shared_port::SharedPorts,
) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let endpoints = (socket.peer_addr()?, socket.local_addr()?);
    // Control and work frames share this TCP connection. A short payload
    // often follows StartWorkConn before its ACK arrives.
    socket.set_nodelay(true).context("set TCP_NODELAY on frp connection")?;
    cfg.tcp_keepalive().apply((&socket).into()).context("apply transport.tcpKeepalive")?;
    if !shared.enabled() {
        return handle_stream(socket, endpoints, acceptor, cfg, services, admission, capacity, transport::Protocol::Tcp).await;
    }
    let mut prefix = [0; shared_port::PREFIX_LEN];
    timeout(TIMEOUT, socket.read_exact(&mut prefix)).await.context("shared port prefix timeout")??;
    drop(admission);
    let (read, write) = socket.into_split();
    let stream = tokio::io::join(std::io::Cursor::new(prefix).chain(read), write);
    if let Some((tls, slots)) = shared.vhost(&prefix) {
        let slot = slots.clone().try_acquire_owned().context("vhost connection limit reached")?;
        return services.routes.serve(stream, endpoints, tls, cfg, slot).await;
    }
    let handshake = shared.handshakes.try_acquire_owned().context("frp handshake limit reached")?;
    handle_stream(stream, endpoints, acceptor, cfg, services, handshake, capacity, transport::Protocol::Tcp).await
}

#[expect(clippy::too_many_arguments, reason = "the stream handler takes ownership of the handshake permit separately from the session capacity")]
async fn handle_stream(socket: impl frp_wire::websocket::TransportIo + 'static, endpoints: transport::Addresses,
    acceptor: TlsAcceptor, cfg: Arc<Config>, services: session::Services,
    handshake: tokio::sync::OwnedSemaphorePermit, capacity: Arc<Semaphore>,
    carrier: transport::Protocol,
) -> Result<()> {
    use transport::{Inbound, Stream};
    let (io, security, protocol, certificate) = timeout(TIMEOUT, transport::accept(socket, &acceptor, cfg.tls_required(), carrier)).await??;
    let mut ingress = transport::Ingress::stream(protocol, security, cfg.tcp_mux());
    ingress.certificate = certificate;
    if !cfg.tcp_mux() {
        return session::independent(Stream::Right(io.compat()), endpoints, security,
            &cfg, services, ingress, handshake, capacity).await;
    }
    let mut mux_config = yamux::Config::default();
    if ingress.tcp_tls_mux() { mux_config.set_split_send_size(frp_wire::mux_keepalive::TCP_PAYLOAD); }
    let configured = usize::try_from(cfg.max_pool_count()).unwrap_or(usize::MAX);
    mux_config.set_max_num_streams(frp_wire::session::capacity::mux_streams(configured));
    ingress.keepalive = Some(frp_wire::mux_keepalive::Observer::default());
    let io = frp_wire::mux_keepalive::observed_transport(io.compat(), cfg.tcp_mux_keepalive_interval(),
                                                        ingress.tcp_tls_mux(), ingress.keepalive.clone());
    let mut mux = yamux::Connection::new(io, mux_config, yamux::Mode::Server);
    let streams = futures::stream::poll_fn(move |cx| {
        mux.poll_next_inbound(cx).map(|next| next.map(|result| {
            let stream = Stream::Left(result?);
            Ok(Inbound { stream, first: None, addresses: endpoints })
        }))
    });
    session::multiplexed(streams, &cfg, services, ingress, handshake, capacity).await
}

async fn accept_loop(listener: Option<TcpListener>, cfg: Arc<Config>, state: admin::State,
                     local: Option<embedded::Local>, tls: TlsAcceptor,
                     ssh: Option<session::ssh::Listener>) -> Result<()> {
    let routes=vhost::Routes::default();
    let connect_routes = vhost::Routes::default();
    let handshakes = Arc::new(Semaphore::new(MAX_SESSIONS));
    let shared = shared_port::SharedPorts::new(&cfg, handshakes.clone());
    anyhow::ensure!(listener.is_some() || !shared.enabled(), "shared web ports require a network control listener");
    // Unclassified TCP sockets must not consume KCP/QUIC handshake slots.
    let tcp_slots = if shared.enabled() {
        Arc::new(Semaphore::new(MAX_SESSIONS))
    } else {
        handshakes.clone()
    };
    // Bind the entire set before starting any listener task. An embedded
    // caller can immediately retry after a later bind fails, without waiting
    // for an aborted task to be polled and release an earlier socket.
    let mut web_listeners = Vec::new();
    for (port,https) in [(cfg.http_mapping_port(),false),(cfg.https_port,true)] {
        if port != 0 && !shared.shares(https) {
            let listener=TcpListener::bind((cfg.proxy_ip(),port)).await.context("bind vhost listener")?;
            web_listeners.push((listener,https));
        }
    }
    let connect = if cfg.tcpmux_port != 0 {
        Some(TcpListener::bind((cfg.proxy_ip(), cfg.tcpmux_port))
            .await.context("bind tcpmuxHTTPConnectPort")?)
    } else { None };
    let kcp_socket = if cfg.kcp_bind_port != 0 {
        Some(tokio::net::UdpSocket::bind((cfg.bind_addr, cfg.kcp_bind_port)).await.context("bind kcpBindPort")?)
    } else { None };
    let quic_endpoint = if cfg.quic_bind_port != 0 {
        Some(quic::bind(&cfg, &tls).await?)
    } else { None };
    let mut vhosts = tokio::task::JoinSet::new();
    for (listener, https) in web_listeners {
        vhosts.spawn(routes.clone().listen(listener,https,cfg.clone()));
    }
    if let Some(listener) = connect {
        vhosts.spawn(tcpmux::listen(listener, connect_routes.clone(), cfg.clone()));
    }
    let mut services = session::Services { state, routes, connect_routes, ..Default::default() };
    services.private.rendezvous = xtcp::Coordinator::new(cfg.nathole_retention());
    let capacity = Arc::new(Semaphore::new(MAX_SESSIONS));
    if let Some(ssh) = ssh {
        vhosts.spawn(ssh.serve(cfg.clone(), services.clone(), capacity.clone()));
    }
    let mut internal_task = local.map(|local| {
        let server = embedded::LinkServer {
            tls: tls.clone(), cfg: cfg.clone(), services: services.clone(),
            handshakes: handshakes.clone(), capacity: capacity.clone(),
        };
        Box::pin(server.run(local))
    });
    if let Some(udp) = kcp_socket {
        vhosts.spawn(kcp::serve(udp, tls.clone(), cfg.clone(), services.clone(), handshakes.clone(), capacity.clone()));
    }
    if let Some(endpoint) = quic_endpoint {
        vhosts.spawn(quic::serve(endpoint, cfg.clone(), services.clone(), handshakes.clone(), capacity.clone()));
    }
    let rendezvous = services.private.rendezvous.clone();
    vhosts.spawn(async move {
        let mut cleanup = tokio::time::interval(Duration::from_secs(30));
        cleanup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            cleanup.tick().await;
            rendezvous.prune().await;
        }
    });
    let cleanup_cfg = cfg.clone();
    vhosts.spawn(async move {
        let mut cleanup = tokio::time::interval(Duration::from_secs(3600));
        cleanup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            cleanup.tick().await;
            cleanup_cfg.allow_ports.prune_history().await;
        }
    });
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            result = async { internal_task.as_mut().unwrap().as_mut().await }, if internal_task.is_some() => {
                result?;
                if listener.is_none() { return Ok(()); }
                internal_task = None;
            }
            Some(ended)=vhosts.join_next(),if !vhosts.is_empty()=>return ended?,
            completed = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = completed { cfg.log.error(format_args!("session task failed: {error}")); }
            }
            result = async { accept_tcp(listener.as_ref().unwrap(), &cfg.log).await }, if listener.is_some() => {
                let (socket, peer) = result?;
                cfg.log.trace(format_args!("accepted frp connection from {peer}"));
                let Ok(permit) = tcp_slots.clone().try_acquire_owned() else { continue };
                let session = handle(socket, tls.clone(), cfg.clone(), services.clone(), permit, capacity.clone(), shared.clone());
                let log = cfg.log.clone();
                tasks.spawn(session.map(move |result| {
                    if let Err(error) = result { log.warn(format_args!("session ended: {error}")); }
                }));
            }
        }
    }
}

#[cfg(feature = "standalone")]
fn verify_frp(cfg: Config) -> Result<()> {
    cfg.ssh_tunnel_gateway.verify_files()?;
    cfg.web_server.acceptor()?;
    cfg.metrics_server.acceptor()?;
    if let Some(warning) = cfg.auth.token_warning() {
        eprintln!("Warning: {warning}");
    }
    cfg.acceptor().map(drop)
}

#[cfg(feature = "standalone")]
async fn command(input: Vec<String>, auto_quic: bool) -> Result<()> {
    if dash::handle(&input).await? { return Ok(()); }
    if rfrp_native::identity::handle("rfrps", &input)? { return Ok(()); }
    let (args, options) = rfrp_config::compat::ConfigOptions::from_cli(input.iter().cloned())?;
    if rfrp_config::compat::migrate::handle("rfrps", rfrp_config::compat::Role::Server, &args,
        |cfg: Config, _| verify_frp(cfg.complete(options)?),
        rfrp_native::private_file::write_new)? {
        return Ok(());
    }
    if args.first().is_some_and(|s| s == "reload") {
        anyhow::ensure!(args == input, "reload does not accept frp startup options");
    }
    if rfrp_config::verify::handle_checked("rfrps", &args, |selected, audit| match selected {
        rfrp_config::Selection::Native(path) => {
            let cfg = rfrp_native::config::ServerConfig::load_with_policy(path, options.exec)?;
            web_config::WebServer::native(cfg.web.as_ref())?.acceptor()?;
            session::ssh::native::Gateway::load(&cfg,path)?;
            rfrp_native::session::verify_server(&cfg)
        }
        rfrp_config::Selection::Frp(path) => {
            let cfg = Config::load_checked(path, options, audit)?;
            verify_frp(cfg)
        }
    })? {
        return Ok(());
    }
    if args.starts_with(&["admin".to_owned(), "reset".to_owned()]) {
        return bootstrap::reset(&args[2..]);
    }
    if args.as_slice() == ["help", "admin"] || args.as_slice() == ["help","admin","reset"] {
        println!("rfrps admin reset [-c rfrps.toml]  Reset the local password. Restart to apply.");
        return Ok(());
    }
    let mut args = args;
    let first = bootstrap::startup(&mut args)?;
    let (config, mode, socket) = match cli::parse(&args)? {
        cli::Action::Print(text) => {
            println!("{text}");
            return Ok(());
        }
        cli::Action::Query(args) => return admin::query(&args).await,
        cli::Action::Serve { config, mode, socket } => (config, mode, socket),
    };
    let admin_socket = socket.unwrap_or_else(admin::default_path);
    let selection = if first.is_some() { rfrp_config::Selection::Native(config) }
        else { rfrp_config::select(mode.as_deref(), &config)? };
    let path = match selection {
        rfrp_config::Selection::Frp(path) => path,
        rfrp_config::Selection::Native(path) => {
            let mut cfg = match &first {
                Some(init) => init.parse(&path)?,
                None => rfrp_native::config::ServerConfig::load_with_policy(&path, options.exec)?,
            };
            if let Some(auth) = &mut cfg.auth { auth.load_startup_token().await?; }
            #[cfg(unix)]
            if let Some(auth) = &cfg.auth {
                auth.warn_permissions(&path);
            }
            let listener = rfrp_native::session::NativeListener::bind(&cfg).await
                .map_err(|err| rfrp_config::diagnostic::bind(&path, "listen", cfg.listen, err))?;
            let protected = matches!(cfg.transport.encryption, rfrp_native::config::Encryption::Required);
            let mut info = json!({"mode":"native","configFile":path,"listen":listener.local_addr()?,
                "proxyBindAddr":cfg.proxy_bind,"encryption":cfg.transport.encryption,
                "metricsListen":cfg.metrics.as_ref().map(|m| m.listen),
                "allowMultiplex":cfg.transport.allows_multiplex(),
                "transportProtocol":cfg.transport.protocol,
                "tls":if protected {Some("1.3")} else {None},
                "authMethod":if let Some(auth) = &cfg.auth {
                    if auth.has_users() { "users" } else { auth.method() }
                } else if protected {"mutual_tls"} else {"scram-sha-256"},
                "disconnectOnDeviceExpiry":cfg.disconnect_on_device_expiry,
                "autoReloadTls":cfg.auto_reload_tls,
                "acceptBackendReports":cfg.accept_backend_reports,
                "portLimitsBytesPerSecond":cfg.bandwidth_limits(),
                "poolCount":cfg.transport.pool_limit(),
                "authorizedAgents":cfg.grants.len()});
            let ssh = if let Some(gateway) = session::ssh::native::Gateway::load(&cfg,&path)? {
                gateway.describe(&mut info);
                Some(gateway.bind().await?)
            } else {None};
            let web = web_config::WebServer::native(cfg.web.as_ref())?.bind().await
                .with_context(|| format!("{} [web.listen] check the dashboard address, port and TLS files", path.display()))?;
            let metrics = match &cfg.metrics {
                Some(m) => Some(rfrp_native::metrics::Listener::loopback(m.listen).await
                    .map_err(|err| rfrp_config::diagnostic::bind(&path, "metrics.listen", m.listen, err))?),
                None => None,
            };
            let prepared = rfrp_native::session::PreparedServer::new(cfg)?.with_auto_quic(auto_quic);
            info["codecCapacity"] = json!(rfrp_native::codec::active_capacity());
            let events = prepared.logger();
            let mut log = rfrp_config::logging::Log::default();
            if !events.enabled() { log.start()?; }
            #[cfg(any(unix, windows))]
            let ipc = rfrp_native::local::Listener::bind(&admin_socket).await?;
            if let Some(init) = first { init.publish(&path)?; }
            if let Some(method @ ("token" | "users")) = info["authMethod"].as_str() {
                eprintln!("Gateway         {} (TLS 1.3, {method})", listener.local_addr()?);
            }
            let reloader = GrantReloader { grants: prepared.grant_reloader(path), log, events: events.clone() };
            let state = admin::State::with_certificates(None, web.as_ref(), None, None)
                .with_native_certificate(prepared.live_certificate())
                .with_sites(prepared.site_certificates())
                .with_native_log(events);
            let mut web_info = info.clone();
            if let Some(object)=web_info.as_object_mut() {object.remove("sshHostKey");}
            #[cfg(any(unix, windows))]
            let manage = admin::serve_bound(ipc, state.clone(), info, Some(reloader));
            #[cfg(not(any(unix, windows)))]
            let manage = admin::serve(&admin_socket, state.clone(), info, Some(reloader));
            return tokio::select! {
                result = state.serve_native_metrics(metrics) => result,
                result = session::ssh::native::serve(ssh, state.clone(), prepared.ssh_routes()) => result,
                result = dashboard::serve(web, state.clone(), web_info) => result,
                result = manage => result,
                result = prepared.serve_until(listener, Arc::new(state.clone()), shutdown_signal()) => result,
            };
        }
    };
    let mut cfg = Config::load(&path, options)?;
    cfg.log.start()?;
    cfg.load_startup_token().await?;
    if let Some(warning) = cfg.auth.token_warning() {
        cfg.log.warn(format_args!("{warning}"));
    }
    let listener = TcpListener::bind((cfg.bind_addr, cfg.bind_port)).await
        .map_err(|err| rfrp_config::diagnostic::bind(&path, "bindPort", cfg.bind_port, err))?;
    let log_info = json!({"to":cfg.log.destination(), "level":cfg.log.level(),
                          "maxDays":cfg.log.max_days(), "disablePrintColor":cfg.log.disable_print_color()});
    let mut info = json!({"compatVersion":VERSION,"configFile":path,
        "enablePrometheus":cfg.enable_prometheus,
        "rfrpAcceptBackendReports":cfg.rfrp_accept_backend_reports,
        "rfrpH2WebSocket":cfg.rfrp_h2_websocket,
        "bindAddr":cfg.bind_addr,"bindPort":listener.local_addr()?.port(),"proxyBindAddr":cfg.proxy_ip(),
        "udpPacketSize":cfg.udp_packet_size,
        "authMethod":cfg.auth.method(),"additionalScopes":cfg.auth.additional_scopes,
        "sshTunnelGateway": cfg.ssh_tunnel_gateway.summary(),
        "heartbeatTimeout":cfg.heartbeat_timeout().map(|v|v.as_secs()).map_or(-1,|s|s as i64),
        "tls":true,"tlsRequired":cfg.tls_required(),"clientCertificateRequired":cfg.requires_client_certificate(),"tcpMux":cfg.tcp_mux(),
        "wireProtocol":"v1","supportedWireProtocols":["v1","v2"],
        "kcpBindPort":cfg.kcp_bind_port, "quicBindPort":cfg.quic_bind_port, "quic":{"maxIdleTimeout":cfg.quic().idle().as_secs(),
            "keepalivePeriod":cfg.quic().keepalive().map(|v|v.as_secs()), "maxIncomingStreams":cfg.quic().streams()},
        "allowPorts":cfg.allow_ports.ranges(),"allowPortsStr":cfg.allow_ports.declared_ranges,
        "vhostHTTPPort":cfg.http_port,"vhostHTTPSPort":cfg.https_port,
        "vhostHTTPTimeout":cfg.http_header_timeout().as_secs(),"custom404Page":cfg.custom_404_page,
        "tcpmuxHTTPConnectPort":cfg.tcpmux_port,"tcpmuxPassthrough":cfg.tcpmux_passthrough,
        "userConnTimeout":cfg.user_conn_timeout,
        "natholeAnalysisDataReserveHours":cfg.nathole_retention_hours(),
        "maxPoolCount":cfg.max_pool_count(),"detailedErrorsToClient":cfg.detailed_errors_to_client(),
        "tcpKeepalive":cfg.tcp_keepalive().seconds(),
        "tcpMuxKeepaliveInterval":cfg.tcp_mux_keepalive_interval().as_secs(),
        "subDomainHost":cfg.sub_domain_host,
        "log":log_info});
    info.as_object_mut().unwrap().extend(cfg.quota_info().as_object().unwrap().clone());
    if let Some(settings) = &cfg.vhost_tls {
        info["rfrpVhostTLS"] = settings.summary();
    }
    cfg.log.info(format_args!("frps listening on {}", listener.local_addr()?));
    let (tls, active, rotation) = cfg.acceptor()?;
    let web = cfg.web_server.bind().await?;
    let metrics = cfg.metrics_server.bind().await?;
    let ssh = if cfg.ssh_tunnel_gateway.bind_port != 0 {
        let ssh = session::ssh::Listener::bind(&cfg).await?;
        info["sshHostKey"] = ssh.host_identity();
        Some(ssh)
    } else { None };
    let vhost = cfg.vhost_tls.as_ref().and_then(|s| s.identity.clone());
    let state = admin::State::with_certificates(Some(active), web.as_ref(), metrics.as_ref(), vhost)
        .with_tls_rotation(rotation)
        .with_port_usage(cfg.allow_ports.usage())
        .with_plugins(&cfg.http_plugins);
    if metrics.is_some() || (cfg.enable_prometheus && web.is_some()) { state.enable_prometheus(); }
    let dashboard_enabled = web.is_some();
    if dashboard_enabled { state.enable_dashboard(); }
    let services_info = info.clone();
    tokio::select! {
        _ = state.expire_offline(), if dashboard_enabled => Ok(()),
        result = rfrp_native::metrics::serve(metrics, { let metrics_state = state.clone(); move || metrics_state.prometheus_text() }) => result,
        result = dashboard::serve(web, state.clone(), services_info) => result,
        result = admin::serve(&admin_socket, state.clone(), info, None) => result,
        result = accept_loop(Some(listener), Arc::new(cfg), state.clone(), None, tls, ssh) => result,
        result = shutdown_signal() => Ok(result?),
    }
}

#[cfg(feature = "standalone")]
#[doc(hidden)]
pub fn run_cli() -> Result<()> {
    let mut args = std::env::args().skip(1).collect();
    let (runtime, capacity, auto) = rfrp_config::runtime::standalone_with_policy(&mut args)?;
    rfrp_native::codec::configure(&runtime, capacity)?;
    let auto_quic = auto && runtime.metrics().num_workers() > 1;
    let result = runtime.block_on(command(args, auto_quic));
    drop(runtime);
    rfrp_config::logging::drain();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::poll_fn;
    use std::net::Ipv4Addr;
    use tokio::net::UdpSocket;

    const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

    #[tokio::test]
    async fn failed_initialization_releases_every_prior_listener_before_returning() {
        for failure in ["tcpmux", "kcp", "quic"] {
            let control = TcpListener::bind((LOCAL,0)).await.unwrap();
            let control_addr = control.local_addr().unwrap();
            let http = TcpListener::bind((LOCAL,0)).await.unwrap();
            let https = TcpListener::bind((LOCAL,0)).await.unwrap();
            let mux = TcpListener::bind((LOCAL,0)).await.unwrap();
            let kcp = UdpSocket::bind((LOCAL,0)).await.unwrap();
            let quic = UdpSocket::bind((LOCAL,0)).await.unwrap();
            let http_addr = http.local_addr().unwrap();
            let https_addr = https.local_addr().unwrap();
            let mux_addr = mux.local_addr().unwrap();
            let kcp_addr = kcp.local_addr().unwrap();
            let cfg: Config = serde_json::from_value(json!({
                "bindAddr":"127.0.0.1", "bindPort":control_addr.port(),
                "vhostHTTPPort":http_addr.port(), "vhostHTTPSPort":https_addr.port(),
                "tcpmuxHTTPConnectPort":mux_addr.port(), "kcpBindPort":kcp_addr.port(),
                "quicBindPort":quic.local_addr().unwrap().port()
            })).unwrap();
            let tls = cfg.acceptor().unwrap().0;
            drop((http, https));
            if failure != "tcpmux" { drop(mux); }
            if failure == "quic" { drop(kcp); }
            let err = timeout(Duration::from_secs(2), accept_loop(Some(control), Arc::new(cfg),
                admin::State::default(), None, tls, None)).await.unwrap().unwrap_err();
            assert!(err.to_string().contains(failure), "{err:#}");
            // No sleep, process exit or runtime shutdown to mask a leaked socket.
            for addr in [control_addr, http_addr, https_addr] {
                drop(std::net::TcpListener::bind(addr).unwrap());
            }
            if failure != "tcpmux" { drop(std::net::TcpListener::bind(mux_addr).unwrap()); }
            if failure == "quic" { drop(std::net::UdpSocket::bind(kcp_addr).unwrap()); }
        }
    }

    #[tokio::test]
    async fn yamux_rejects_third_stream_before_login_without_publishing_state() {
        use futures::AsyncWriteExt as _;
        let cfg: Config = serde_json::from_value(json!({"transport":{"tls":{"force":false}}})).unwrap();
        let tls = cfg.acceptor().unwrap().0;
        let (client, server) = tokio::io::duplex(8192);
        let slots = Arc::new(Semaphore::new(1));
        let services = session::Services::default();
        let state = services.state.clone();
        let addr = (LOCAL, 7000).into();
        let task = tokio::spawn(handle_stream(server, (addr,addr), tls, Arc::new(cfg), services,
            Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(), slots.clone(), transport::Protocol::Tcp));
        let mut mux = yamux::Connection::new(client.compat(), yamux::Config::default(), yamux::Mode::Client);
        let mut streams = Vec::new();
        for _ in 0..3 {
            let mut stream = poll_fn(|cx| mux.poll_new_outbound(cx)).await.unwrap();
            stream.write_all(b"o").await.unwrap();
            streams.push(stream);
        }
        let driver = tokio::spawn(async move {
            while let Some(Ok(_)) = poll_fn(|cx| mux.poll_next_inbound(cx)).await {}
        });
        let err = timeout(Duration::from_secs(2),task).await.unwrap().unwrap().unwrap_err();
        assert!(err.to_string().contains("too many streams before login"), "{err:#}");
        assert_eq!(slots.available_permits(),1);
        assert_eq!(state.embedded_snapshot("status",0,&json!({"mode":"frp"})).unwrap()["clients"],0);
        driver.abort();
        let _ = driver.await;
    }
}

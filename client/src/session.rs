use rfrp_config::compat::{AuthScope, BandwidthLimitMode};
use std::collections::HashMap;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, RwLock};
use std::task::Poll;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use frp_wire::{bandwidth::Limiter, v1, work_v1::RelayBuffers};
use frp_wire::session::{capacity, Format, Negotiation, BackendReport, DialFailure, DialOutcome, BACKEND_REPORT};
use futures::{future::poll_fn, stream, AsyncRead, AsyncWrite, StreamExt};
use serde_json::json;
use tokio::{
    io::AsyncWriteExt,
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::TlsConnector;
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use yamux::{Connection, Mode, Stream};

use crate::config::{Config, Proxy, Routes};
use crate::plugin::Plugin;

mod visitor;
mod xtcp;
mod routes;
mod registrations;
pub(crate) mod heartbeat;
pub(crate) mod work_auth;
mod kcp_tls;
mod http_work;

const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_XTCP_STREAMS: usize = 256;
type Open = oneshot::Sender<Stream>;
use frp_wire::websocket::{self, BoxedIo};
pub(crate) type TransportStream = futures::future::Either<Stream, tokio_util::compat::Compat<BoxedIo>>;

#[derive(Clone)]
enum Opener {
    Mux(mpsc::Sender<Open>),
    Quic(quinn::Connection),
    Direct(Arc<Config>, Option<TlsConnector>, watch::Receiver<Arc<Routes>>),
}

impl Opener {
    async fn open(&self) -> Result<TransportStream> {
        match self {
            Self::Mux(opens) => Ok(TransportStream::Left(open_stream(opens).await?)),
            Self::Quic(connection) => {
                let (send, recv) = timeout(DIAL_TIMEOUT, connection.open_bi()).await
                    .context("opening QUIC stream timed out")??;
                let stream: BoxedIo = Box::new(tokio::io::join(recv, send));
                Ok(TransportStream::Right(stream.compat()))
            }
            Self::Direct(config, tls, routes) => {
                let dns = routes.borrow().plugin_dns.clone();
                Ok(TransportStream::Right(dial_transport(config, &dns, tls.as_ref(), false).await?.compat()))
            }
        }
    }
}

struct SessionProxies {
    work_auth: Option<Arc<work_auth::WorkAuth>>,
    reports: Option<mpsc::Sender<BackendReport>>,
    xtcp_streams: Arc<tokio::sync::Semaphore>,
    backends: RwLock<HashMap<String, Arc<Backend>>>,
}

struct Backend {
    dns: crate::dns::Resolver,
    tls2raw: Option<Arc<crate::status::tls2raw::Stats>>,
    datagrams: Option<Arc<crate::udp::Budget>>,
    report: bool,
    format: Format,
    proxy: Arc<Proxy>,
    generation: u64,
    available: Arc<AtomicBool>,
    registered: AtomicBool,
    limiter: Option<Limiter>,
    retired: watch::Sender<RouteState>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteState { Active, Removed, Draining }

impl SessionProxies {
    fn get(&self, name: &str) -> Option<Arc<Backend>> {
        self.backends.read().unwrap().get(name).cloned()
    }
}

async fn dial_transport(config: &Config, dns: &crate::dns::Resolver, tls: Option<&TlsConnector>, login: bool) -> Result<BoxedIo> {
    let protocol = config.protocol();
    let progress = (login && protocol == "kcp" && tls.is_some()
        && config.transport.tcp_mux == Some(false) && config.transport.gateway_proxy.is_none()
        && config.virtual_link.is_none()).then(frp_wire::kcp::DialProgress::default);
    let socket: BoxedIo = match &config.virtual_link {
        Some(link) => Box::new(timeout(DIAL_TIMEOUT, link.connect()).await
            .context("virtual listener queue timed out")??),
        None => crate::dial::gateway(config, dns, progress.clone()).await?,
    };
    let host = config.server_addr.as_deref().unwrap_or("0.0.0.0");
    let http_host = if protocol == "wss" {
        config.transport.tls.server_name.as_deref().unwrap_or(host)
    } else { host };
    let mut authority = if http_host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{http_host}]")
    } else { http_host.to_owned() };
    if protocol == "websocket" { authority.push_str(&format!(":{}", config.server_port.unwrap_or(7000))); }
    let handshake = async {
        let mut io = socket;
        if protocol == "websocket" { io = websocket::connect(io, &authority, false).await?; }
        if let Some(tls) = tls {
            if protocol != "wss" && config.transport.tls.disable_custom_tls_first_byte == Some(false) {
                io.write_all(&[0x17]).await?;
            }
            io = Box::new(tls.connect(config.tls_server_name()?, io).await?);
        }
        if protocol == "wss" { io = websocket::connect(io, &authority, true).await?; }
        Ok(io)
    };
    tokio::pin!(handshake);
    let result = timeout(DIAL_TIMEOUT, &mut handshake).await;
    if result.is_err() && progress.is_some_and(|p| p.acknowledged_without_response()) {
        // frps v0.72 serializes TLS first-byte detection on this listener.
        // A retiring association can occupy it for 10 s while the new KCP
        // peer already ACKs our ClientHello. Continue the same TLS handshake
        // once, without opening another socket or sending a second login.
        config.log.warn(format_args!("KCP login acknowledged without TLS response after 10s, allowing 22s for frps"));
        return timeout(Duration::from_secs(22), handshake).await.context("frp transport handshake timed out")?;
    }
    result.context("frp transport handshake timed out")?
}

pub async fn run(config: Arc<Config>, tls: &Option<TlsConnector>, run_id: &mut String, desired: watch::Receiver<Arc<Routes>>) -> Result<()> {
    // Take a snapshot per dial, including reconnects while the gateway is offline.
    let dns = desired.borrow().plugin_dns.clone();
    if config.protocol() == "quic" {
        let connection = crate::dial::quic_gateway(&config, &dns, tls.as_ref().context("missing QUIC TLS configuration")?).await?;
        let opener = Opener::Quic(connection.clone());
        let control = opener.open().await?;
        let result = session(control, config, run_id, opener, desired, None).await;
        connection.close(0u8.into(), b"control session closed");
        return result;
    }
    let socket = dial_transport(&config, &dns, tls.as_ref(), true).await?;
    if config.transport.tcp_mux == Some(false) {
        let opener = Opener::Direct(config.clone(), tls.clone(), desired.clone());
        return session(TransportStream::Right(socket.compat()), config, run_id, opener, desired, None).await;
    }
    let tcp_tls = config.protocol() == "tcp" && config.virtual_link.is_none() && tls.is_some();
    let observer = frp_wire::mux_keepalive::Observer::default();
    let io = frp_wire::mux_keepalive::observed_transport(socket.compat(),
        config.transport.tcp_mux_keepalive_interval.interval(), tcp_tls, Some(observer.clone()));
    let mut mux_config = yamux::Config::default();
    if tcp_tls { mux_config.set_split_send_size(frp_wire::mux_keepalive::TCP_PAYLOAD); }
    let stream_limit = capacity::mux_streams(usize::from(config.transport.pool_count.unwrap_or(1)));
    mux_config.set_max_num_streams(stream_limit);
    if tcp_tls {
        // Yamux grants each stream its own initial window. Bound only the
        // shared auto-growth budget so slow backends propagate backpressure
        // before compressed streams can accumulate large decoded backlogs.
        const WINDOW_GROWTH: usize = 8 * 1024 * 1024;
        let initial = stream_limit * yamux::DEFAULT_CREDIT as usize;
        mux_config.set_max_connection_receive_window(Some(initial + WINDOW_GROWTH));
    }
    let mut yamux = Connection::new(io, mux_config, Mode::Client);
    let control = timeout(DIAL_TIMEOUT, poll_fn(|cx| yamux.poll_new_outbound(cx))).await??;
    let (request_open, opens) = mpsc::channel(32);
    tokio::select! {
        result = session(TransportStream::Left(control), config, run_id, Opener::Mux(request_open), desired,
                         Some(observer)) => result,
        result = drive(&mut yamux, opens) => result,
    }
}

// Both directions must be polled even when the remote's stream window is full.
async fn drive<S: AsyncRead + AsyncWrite + Unpin>(
    mux: &mut Connection<S>,
    mut requests: mpsc::Receiver<Open>,
) -> Result<()> {
    let mut waiting = None;
    poll_fn(|cx| {
        match mux.poll_next_inbound(cx) {
            Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error.into())),
            Poll::Ready(Some(Ok(_))) => {
                return Poll::Ready(Err(anyhow!("unexpected inbound yamux stream")))
            }
            Poll::Ready(None) => return Poll::Ready(Err(anyhow!("frps disconnected"))),
            Poll::Pending => {}
        }
        if waiting.is_none() {
            match requests.poll_recv(cx) {
                Poll::Ready(Some(request)) => waiting = Some(request),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        match mux.poll_new_outbound(cx) {
            Poll::Ready(Ok(stream)) => {
                let _ = waiting.take().unwrap().send(stream);
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err.into())),
            Poll::Pending => Poll::Pending,
        }
    })
    .await
}

fn login_message(config: &Config, run_id: &str) -> Result<serde_json::Value> {
    let mut message = json!({
        "version": "0.72.0", "user": config.user, "client_id": config.client_id,
        "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
        "pool_count": config.transport.pool_count.unwrap_or(1).max(1), "run_id": run_id,
    });
    if let Some(metas) = config.metadatas.as_ref().filter(|m| !m.is_empty()) {
        message["metas"] = json!(metas);
    }
    if !config.rfrp_report_backends.is_empty() {
        message["rfrp_backend_v1"] = true.into();
    }
    v1::sign_token_message(&mut message, &config.auth.token)?;
    Ok(message)
}

#[derive(Debug)]
struct LoginFailure(&'static str);

impl std::fmt::Display for LoginFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

pub(super) fn login_failure(error: &anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<LoginFailure>().map(|cause| cause.0)
}

async fn login(control: &mut TransportStream, config: &Config, run_id: &str) -> Result<(String, Negotiation, bool)> {
    let mut login = login_message(config, run_id)?;
    if let Some(oidc) = &config.oidc { login["privilege_key"] = oidc.token().await?.into(); }
    let (negotiated, body) = frp_wire::session::client_login(control, config.wire_format(),
        json!({"transport":config.protocol(),"tls":config.tunnel_tls(),"tcpMux":config.transport.tcp_mux.unwrap_or(true)}),
        login).await?;
    let err = body["error"].as_str().unwrap_or_default();
    if !err.is_empty() {
        return Err(anyhow!("frps refused login: {err}").context(LoginFailure("login_rejected")));
    }
    Ok((body["run_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("empty run_id")?
        .to_owned(), negotiated, !config.rfrp_report_backends.is_empty() && body["rfrp_backend_v1"] == true))
}

async fn authenticate_scoped(msg: &mut serde_json::Value, config: &Config) -> Result<()> {
    if let Some(oidc) = &config.oidc { msg["privilege_key"] = oidc.token().await?.into(); }
    else { v1::sign_token_message(msg, &config.auth.token)?; }
    Ok(())
}

pub(crate) fn registration(name: &str, proxy: &Proxy) -> serde_json::Value {
    let mut message = json!({"proxy_name": name, "proxy_type": proxy.kind, "remote_port": proxy.remote_port, "custom_domains": proxy.custom_domains, "locations":proxy.locations});
    if matches!(proxy.kind.as_str(), "stcp" | "sudp" | "xtcp") {
        if !proxy.secret_key.is_empty() {
            message["sk"] = json!(proxy.secret_key);
        }
        if !proxy.allow_users.is_empty() {
            message["allow_users"] = json!(proxy.allow_users);
        }
    }
    if proxy.transport.use_encryption { message["use_encryption"] = true.into(); }
    if proxy.transport.use_compression { message["use_compression"] = true.into(); }
    let bandwidth = proxy.transport.bandwidth_limit.as_str();
    if !bandwidth.is_empty() {
        message["bandwidth_limit"] = json!(bandwidth);
    }
    if proxy.transport.bandwidth_limit_mode == BandwidthLimitMode::Server {
        message["bandwidth_limit_mode"] = json!(proxy.transport.bandwidth_limit_mode.as_str());
    }
    if let Some(metas) = proxy.metadatas.as_ref().filter(|m| !m.is_empty()) {
        message["metas"] = json!(metas);
    }
    if let Some(annotations) = proxy.annotations.as_ref().filter(|a| !a.is_empty()) {
        message["annotations"] = json!(annotations);
    }
    if !proxy.subdomain.is_empty() {
        message["subdomain"] = json!(proxy.subdomain);
    }
    if !proxy.load_balancer.group.is_empty() {
        message["group"] = json!(proxy.load_balancer.group);
        message["group_key"] = json!(proxy.load_balancer.group_key);
    }
    if let Some(multiplexer) = &proxy.multiplexer {
        message["multiplexer"] = json!(multiplexer);
    }
    if matches!(proxy.kind.as_str(), "http" | "tcpmux") {
        message["http_user"] = json!(proxy.http_user);
        message["http_pwd"] = json!(proxy.http_password);
        message["route_by_http_user"] = json!(proxy.route_user);
    }
    if proxy.kind == "http" {
        message["host_header_rewrite"] = json!(proxy.host_header_rewrite);
        message["headers"] = json!(proxy.request_headers.set);
        message["response_headers"] = json!(proxy.response_headers.set);
    }
    message
}

pub fn check_config_frames(config: &Config) -> Result<()> {
    if config.metadatas.as_ref().is_some_and(|m| !m.is_empty()) {
        config.wire_format().frame(b'o', login_message(config, "")?).context("login with metadatas exceeds the frp frame limit")?;
    }
    Ok(())
}

pub(crate) fn check_proxy_frame(format: Format, name: &str, proxy: &Proxy) -> Result<()> {
    format.frame(b'p', registration(name, proxy))
        .with_context(|| format!("[{name}] registration exceeds the frp {} frame limit", format.version()))?;
    Ok(())
}

async fn session(
    mut control: TransportStream,
    config: Arc<Config>,
    run_id: &mut String,
    open: Opener,
    mut desired: watch::Receiver<Arc<Routes>>,
    keepalive: Option<frp_wire::mux_keepalive::Observer>,
) -> Result<()> {
    config.status.authenticating();
    let (new_id, negotiated, reporting) = timeout(DIAL_TIMEOUT, login(&mut control, &config, run_id))
        .await
        .context("login timeout").context(LoginFailure("login_timeout"))??;
    *run_id = new_id;
    config.log.debug(format_args!("[{run_id}] logged in over {} using {}", config.protocol(), negotiated.format.version()));
    let work_key = v1::stream_key(&config.auth.token);
    let format = negotiated.format;
    // Only arm a control stream after LoginResp succeeds. A late TLS close
    // on a denied KCP conversation can reopen it on an upstream listener.
    let control = close_assigned(control, &config);
    let (reader, mut writer) = negotiated.control(control, &config.auth.token, true)?;
    let (nat, mut nat_messages) = xtcp::Control::new();
    // try_unfold retains a partially consumed frame when another select arm wins.
    let frames = stream::try_unfold(reader, |mut reader| async move {
        let frame = reader.receive().await?;
        Ok::<_, anyhow::Error>(Some((frame, reader)))
    });
    futures::pin_mut!(frames);
    let (reports, mut outcomes) = mpsc::channel(capacity::ACTIVE_WORK);
    let proxies = Arc::new(SessionProxies {
        work_auth: (config.oidc.is_some() && config.auth.additional_scopes.contains(&AuthScope::NewWorkConns))
            .then(Arc::default),
        reports: reporting.then_some(reports),
        backends: RwLock::default(), xtcp_streams: Arc::new(tokio::sync::Semaphore::new(MAX_XTCP_STREAMS)),
    });
    let (events, mut health_events) = mpsc::channel(64);
    let mut routes = routes::Active::new(proxies.clone(), events, &config);
    let heartbeat = Arc::new(heartbeat::Heartbeat::new(config.transport.heartbeat_interval,
                                                       config.transport.heartbeat_timeout));
    config.status.control(config.protocol(), format.version(), keepalive, heartbeat.clone(), proxies.work_auth.clone());
    let control_loop = async {
        let initial = desired.borrow_and_update().clone();
        routes.apply(initial, &config, run_id, &open, &nat, format, &mut writer).await?;
        let mut transfers = JoinSet::new();
        let work_limit = capacity::work_tasks(usize::from(config.transport.pool_count.unwrap_or(1)));
        let ping = heartbeat.next_ping(&config, true);
        tokio::pin!(ping);
        loop {
            tokio::select! {
                Ok(()) = desired.changed() => {
                    let next = desired.borrow_and_update().clone();
                    routes.apply(next, &config, run_id, &open, &nat, format, &mut writer).await?;
                }
                received = frames.next() => {
                    let (kind, msg) = received.context("control stream ended")??;
                    if kind != b'4' { heartbeat.frame(false); }
                    match kind {
                        b'm' => nat.deliver(msg),
                        b'2' => {
                            let name = msg["proxy_name"].as_str().context("response missing proxy name")?;
                            let err = msg["error"].as_str().unwrap_or_default();
                            if !routes.registrations.response(name, err.is_empty(), tokio::time::Instant::now())? {
                                continue;
                            }
                            if let Some(backend) = proxies.get(name) {
                                backend.registered.store(err.is_empty(), Ordering::Release);
                            }
                            routes.status.update(name, if err.is_empty() { "running" } else { "start error" }, err,
                                msg["remote_addr"].as_str().unwrap_or_default(), config.server_addr.as_deref().unwrap_or("0.0.0.0"),
                                routes.registrations.deadline(name));
                            if err.is_empty() {
                                config.log.info(format_args!("[{name}] start proxy success {}", msg["remote_addr"]));
                            } else {
                                config.log.warn(format_args!("[{name}] registration failed: {err}"));
                            }
                        }
                        b'r' => {
                            // A completed task remains in JoinSet until reaped. A
                            // burst of requests must not strand replacement slots.
                            while transfers.len() >= work_limit {
                                let Some(done) = transfers.try_join_next() else { break };
                                if let Err(error) = done? {
                                    config.log.warn(format_args!("work connection closed: {error:#}"));
                                }
                            }
                            if transfers.len() < work_limit {
                                transfers.spawn(forward(config.clone(), run_id.clone(), open.clone(), proxies.clone(), work_key, nat.clone(), format));
                            } else {
                                config.log.warn(format_args!("work request declined: concurrent work limit reached"));
                            }
                        }
                        b'4' => {
                            if !msg.is_object() || !optional_pong_success(&msg["error"]) {
                                return Err(anyhow!("frps rejected heartbeat").context(LoginFailure("heartbeat_rejected")));
                            }
                            heartbeat.frame(true);
                        }
                        _ => bail!("unsupported control message {kind}"),
                    }
                }
                Some((kind, msg)) = nat_messages.recv() => {
                    timeout(DIAL_TIMEOUT, writer.send(kind, msg)).await??;
                }
                Some(outcome) = outcomes.recv(), if reporting => {
                    timeout(DIAL_TIMEOUT, writer.send(BACKEND_REPORT, serde_json::to_value(outcome)?)).await??;
                }
                (name, timed_out) = routes.registrations.next_retry() => {
                    if timed_out {
                        config.log.warn(format_args!("[{name}] registration response timed out; retrying"));
                    } else {
                        config.log.info(format_args!("[{name}] retrying rejected registration"));
                    }
                    routes.register(&name, &mut writer).await?;
                }
                Some((name, generation, healthy)) = health_events.recv() => {
                    let Some(backend) = proxies.get(&name) else { continue };
                    if backend.generation != generation { continue; }
                    backend.available.store(healthy, Ordering::Release);
                    if healthy {
                        if let Some(at) = routes.registrations.resume_rejected(&name) {
                            routes.status.retry_deadline(&name, Some(at));
                            config.log.info(format_args!("[{name}] backend healthy, resuming registration backoff"));
                            continue;
                        }
                        config.log.info(format_args!("[{name}] backend healthy; registering proxy"));
                        routes.register(&name, &mut writer).await?;
                    } else {
                        if routes.registrations.pause_rejected(&name) {
                            routes.status.retry_deadline(&name, None);
                            config.log.warn(format_args!("[{name}] backend unhealthy, pausing registration retry"));
                            continue;
                        }
                        routes.registrations.cancel(&name);
                        routes.status.update(&name, "check failed", "", "", "", None);
                        backend.registered.store(false, Ordering::Release);
                        config.log.warn(format_args!("[{name}] backend unhealthy; withdrawing proxy"));
                        timeout(DIAL_TIMEOUT, writer.send(b'c',json!({"proxy_name":name}))).await??;
                    }
                }
                message = &mut ping => {
                    timeout(DIAL_TIMEOUT, writer.send(b'h', message)).await??;
                    heartbeat.sent();
                    ping.set(heartbeat.next_ping(&config, false));
                }
                Some(result) = transfers.join_next(), if !transfers.is_empty() => {
                    if let Err(error) = result? {
                        config.log.warn(format_args!("work connection closed: {error:#}"));
                    }
                }
            }
        }
    };
    // Cover stalled control writes and route updates as well as idle reads.
    tokio::select! {
        biased;
        _ = heartbeat.expired() => Err(anyhow!("heartbeat timeout").context(LoginFailure("heartbeat_timeout"))),
        result = control_loop => result,
    }
}

fn optional_pong_success(error: &serde_json::Value) -> bool {
    error.is_null() || error.as_str() == Some("")
}

async fn open_stream(opens: &mpsc::Sender<Open>) -> Result<Stream> {
    let (send, recv) = oneshot::channel();
    timeout(DIAL_TIMEOUT, async {
        opens.send(send).await.context("yamux driver stopped")?;
        Ok::<_, anyhow::Error>(recv.await?)
    })
    .await
    .context("opening yamux stream")?
}

async fn forward(
    config: Arc<Config>,
    run_id: String,
    opens: Opener,
    proxies: Arc<SessionProxies>,
    work_key: [u8; 16],
    nat: xtcp::Control,
    format: Format,
) -> Result<()> {
    let mut registration = json!({"run_id": run_id});
    if let Some(auth) = &proxies.work_auth {
        let source = config.oidc.as_ref().context("missing OIDC provider")?;
        registration["privilege_key"] = auth.token(source).await?.into();
    }
    // ReqWorkConn has no urgency flag. Yield once without a timer before a new TCP/TLS dial.
    if matches!(&opens, Opener::Direct(_, Some(_), _))
        && config.protocol() == "tcp" && config.virtual_link.is_none()
    {
        tokio::task::yield_now().await;
    }
    let mut work = opens.open().await?;
    if config.oidc.is_none() && config.auth.additional_scopes.contains(&AuthScope::NewWorkConns) {
        // Keep the shared token timestamp as close to the send as possible.
        v1::sign_token_message(&mut registration, &config.auth.token)?;
    }
    timeout(DIAL_TIMEOUT, format.open(&mut work, b'w', registration)).await??;
    // A prewarmed work connection may legitimately be idle until the next visitor arrives.
    let (kind, start) = format.receive(&mut work).await?;
    ensure!(kind == b's', "expected StartWorkConn");
    let err = start["error"].as_str().unwrap_or_default();
    ensure!(err.is_empty(), "frps declined work connection: {err:?}");
    let name = start["proxy_name"]
        .as_str()
        .context("missing target service name")?;
    // Acquire before reading the active route table so publishing an empty
    // snapshot cannot miss a concurrently assigned stream. Idle work is excluded.
    let mut transfer = config.stream_transfers.as_ref().map(|tracker| tracker.token());
    let backend = proxies.get(name).context("frps requested unknown service")?;
    // XTCP sessions track each accepted business stream separately. An idle
    // peer tunnel or UDP association cannot determine stream completion.
    let stream_work = !matches!(backend.proxy.kind.as_str(), "udp" | "sudp" | "xtcp")
        && !matches!(backend.proxy.plugin, Some(Plugin::VirtualNet));
    if !stream_work {
        drop(transfer.take());
    }
    config.log.trace(format_args!("[{run_id}] work assigned to [{name}]"));
    ensure!(backend.available.load(Ordering::Acquire), "backend is unhealthy");
    let proxy = &backend.proxy;
    if proxy.kind == "xtcp" {
        let mut retired = backend.retired.subscribe();
        let (kind, notice) = tokio::select! {
            biased;
            _ = retired.wait_for(|state| *state != RouteState::Active) => return Ok(()),
            notice = timeout(DIAL_TIMEOUT, format.receive(&mut work)) => notice??,
        };
        ensure!(kind == b'5', "expected NatHoleSid");
        drop(work);
        let sid = notice["sid"].as_str().context("missing XTCP session ID")?.to_owned();
        return xtcp::provide(nat, config, proxies, backend, start, sid).await;
    }
    let target = (
        proxy.local_ip.as_deref().unwrap_or("127.0.0.1"),
        proxy.local_port,
    );
    let version = proxy.transport.proxy_protocol_version;
    let limiter = backend.limiter.as_ref();
    // A rejected login or idle registration must not send a new TLS record
    // after the gateway has already closed its KCP association. Only an
    // assigned work connection needs a cancellation-time close notification.
    let work = if stream_work { close_assigned(work, &config) } else { work };
    let work = frp_wire::work_v1::wrap_client(work, proxy.transport.use_compression,
        proxy.transport.use_encryption.then_some(work_key), limiter);
    let report = proxies.reports.as_ref().filter(|_| backend.report)
        .zip(start["rfrp_backend_ticket"].as_str())
        .filter(|(_, ticket)| ticket.len() == 32 && ticket.bytes().all(|b| b.is_ascii_hexdigit()));
    if matches!(proxy.kind.as_str(), "udp" | "sudp") {
        let budget = backend.datagrams.clone().context("missing datagram budget")?;
        let mut retired = backend.retired.subscribe();
        let report = report.map(|(sender, ticket)| crate::udp::Report::new(sender.clone(), ticket.to_owned()));
        return tokio::select! {
            biased;
            _ = retired.wait_for(|state| *state != RouteState::Active) => Ok(()),
            result = async {
                let address = backend.dns.lookup(target.0, target.1).await
                    .map_err(anyhow::Error::from)
                    .and_then(|addresses| addresses.into_iter().next().context("no UDP backend address"))
                    .inspect_err(|_| {
                        if let Some(r) = &report { r.finish(DialOutcome::Failed(DialFailure::ResolveFailed)); }
                    })?;
                crate::udp::forward(work, address, config.udp_packet_size, version, limiter.is_some(),
                                    format, report, budget).await
            } => result,
        };
    }
    if matches!(proxy.plugin, Some(Plugin::VirtualNet)) {
        let mut retired = backend.retired.subscribe();
        return tokio::select! {
            result = forward_backend(work.compat(), &backend, name, &start, &config, None) => result,
            _ = retired.wait_for(|state| *state != RouteState::Active) => Ok(()),
        };
    }
    // A stock frps pools HTTP work by route, without a route generation.
    // Keep its visitor-facing connection alive but retire reusable upstream
    // connections after one response when this client can replace routes.
    if proxy.kind == "http" && config.stream_transfers.is_some() {
        let http: BoxedIo = Box::new(http_work::SingleResponse::new(work.compat()));
        return forward_backend(http, &backend, name, &start, &config, report).await;
    }
    forward_backend(work.compat(), &backend, name, &start, &config, report).await
}

fn close_assigned(work: TransportStream, config: &Config) -> TransportStream {
    if config.protocol() == "kcp" && config.transport.tcp_mux == Some(false) && config.tunnel_tls() {
        if let TransportStream::Right(io) = work {
            let stream: BoxedIo = Box::new(kcp_tls::ClosingStream::new(
                io.into_inner(), config.kcp_shutdown.clone()));
            return TransportStream::Right(stream.compat());
        }
    }
    work
}

type ReportTarget<'a> = Option<(&'a mpsc::Sender<BackendReport>, &'a str)>;

async fn forward_backend(
    work: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    backend: &Backend, name: &str, start: &serde_json::Value, config: &Config,
    report: ReportTarget<'_>,
) -> Result<()> {
    let log = &config.log;
    let proxy = &backend.proxy;
    let header = proxy.transport.proxy_protocol_version.stream_header(start)?;
    let target = (proxy.local_ip.as_deref().unwrap_or("127.0.0.1"), proxy.local_port);
    match &proxy.plugin {
        Some(Plugin::VirtualNet) => config.controller.as_ref().context("missing VirtualNet TUN")?.bridge(work, None).await,
        Some(Plugin::HttpProxy(proxy, _)) => proxy.serve(work).await,
        Some(Plugin::StaticFile(site)) => site.serve(work).await,
        Some(Plugin::Socks5(proxy)) => proxy.serve(work).await,
        Some(Plugin::Https(front)) => {
            let source = start["src_addr"].as_str().and_then(|s| s.parse().ok());
            let log = log.clone();
            let name = name.to_owned();
            front.bridge.clone().serve_tls(work, &front.identity.acceptor, source, move |error|
                log.warn(format_args!("[{name}] HTTPS bridge backend request failed: {error}"))).await
        }
        Some(Plugin::Http2Http(bridge) | Plugin::Http2Https(bridge, _)) =>
            bridge.serve(work, |error| log.warn(format_args!("[{name}] HTTP bridge backend request failed: {error}"))).await,
        #[cfg(unix)]
        Some(Plugin::UnixDomainSocket(path)) => {
            let backend = timeout(DIAL_TIMEOUT, crate::plugin::connect_unix(path)).await
                .with_context(|| format!("[{name}] Unix socket connect timeout"))??;
            relay(work, backend, header, RelayBuffers::DEFAULT).await
        }
        Some(Plugin::Tls2Raw { local_addr, identity }) => {
            let result = timeout(DIAL_TIMEOUT, identity.acceptor.accept(work)).await;
            if let Some(stats) = &backend.tls2raw { stats.handshake(&result); }
            let tls = result
                .with_context(|| format!("[{name}] visitor TLS handshake timeout"))?
                .with_context(|| format!("[{name}] visitor TLS handshake failed"))?;
            relay_tcp(tls, (&local_addr.host, local_addr.port), header, name, backend,
                      RelayBuffers::DEFAULT, report).await
        }
        None => {
            let buffers = if proxy.kind == "tcp" {
                let tcp_tls_mux = config.protocol() == "tcp" && config.virtual_link.is_none()
                    && config.tunnel_tls() && config.transport.tcp_mux != Some(false);
                RelayBuffers::tcp(proxy.transport.use_compression, proxy.transport.use_encryption, tcp_tls_mux)
            } else {
                RelayBuffers::DEFAULT
            };
            relay_tcp(work, target, header, name, backend, buffers, report).await
        }
    }
}

async fn relay_tcp(
    work: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    target: (&str, u16),
    header: Option<Vec<u8>>,
    name: &str,
    backend: &Backend,
    buffers: RelayBuffers,
    report: ReportTarget<'_>,
) -> Result<()> {
    let result = timeout(DIAL_TIMEOUT, backend.dns.connect(target.0, target.1)).await;
    if let Some(stats) = &backend.tls2raw { stats.dial(&result); }
    if let Some((sender, ticket)) = report {
        use std::io::ErrorKind;
        let outcome = match &result {
            Ok(Ok(socket)) => socket.peer_addr().ok().map(DialOutcome::Connected),
            Err(_) => Some(DialOutcome::Failed(DialFailure::Timeout)),
            Ok(Err(error)) => Some(DialOutcome::Failed(match error.kind() {
                ErrorKind::ConnectionRefused => DialFailure::Refused,
                ErrorKind::TimedOut => DialFailure::Timeout,
                ErrorKind::NetworkUnreachable | ErrorKind::HostUnreachable => DialFailure::Unreachable,
                _ => DialFailure::ConnectFailed,
            })),
        };
        if let Some(outcome) = outcome {
            // Diagnostic congestion must never hold up or fail the business stream.
            let _ = sender.try_send(BackendReport { ticket: ticket.into(), outcome });
        }
    }
    let backend = result
        .with_context(|| format!("[{name}] backend connect timeout"))?
        .with_context(|| format!("[{name}] backend connect failed"))?;
    backend.set_nodelay(true).context("set TCP_NODELAY on local backend")?;
    relay(work, backend, header, buffers).await
}

async fn relay(
    mut work: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    mut backend: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    header: Option<Vec<u8>>,
    buffers: RelayBuffers,
) -> Result<()> {
    if let Some(header) = header {
        timeout(DIAL_TIMEOUT, backend.write_all(&header))
            .await
            .context("backend PROXY header write timeout")??;
    }
    tokio::io::copy_bidirectional_with_sizes(
        &mut backend, &mut work, buffers.to_tunnel, buffers.from_tunnel,
    ).await?;
    Ok(())
}

use super::{admin, config::Config, TIMEOUT, VERSION};
use admin::registrations::Rejection;
use crate::tcp_group::{Groups, Ingress};
use crate::{
    vhost::Routes,
    work::{Dialer, Pool},
};
use anyhow::{bail, ensure, Context, Result};
use frp_wire::v1;
use frp_wire::session::{capacity::{ACTIVE_WORK as MAX_FLOWS, ACTIVE_VISITORS, EXTRA_IDLE as POOL_HEADROOM, MAX_PREWARM}, First, Format};
use futures::{stream::FuturesUnordered, StreamExt, AsyncReadExt, FutureExt};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use crate::transport::{Addresses, DirectSessions, Inbound, Stream};

mod controls;
mod prelogin;
mod registration;
pub use registration::Names;
use registration::Resource;
pub(crate) use prelogin::{independent, multiplexed};
use prelogin::Link;
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "SSH gateway settings are validated in both modes but only standalone gateways can bind."))]
pub(crate) mod ssh;
#[cfg(test)]
mod tcpmux_tests;

const WORK_HEADER_CONCURRENCY: usize = 32;
// A single read can contain replacements for a full burst of assignments,
// a batch of initial work and independent inbound visitor connections.
const INBOUND_CAPACITY: usize = MAX_FLOWS + WORK_HEADER_CONCURRENCY + ACTIVE_VISITORS;

fn negotiated_pool(login: &Value, max_pool_count: i64) -> Result<usize> {
    let requested = match login.get("pool_count") {
        None | Some(Value::Null) => 0,
        Some(value) => value.as_i64().context("pool_count must be an integer")?,
    };
    ensure!(requested >= 0, "pool_count must be non-negative");
    let target = requested.min(max_pool_count);
    ensure!(target <= MAX_PREWARM as i64, "negotiated pool_count {target} exceeds the yamux session budget ({MAX_PREWARM})");
    Ok(target as usize)
}

// No data is legal between NewWorkConn and StartWorkConn. Check only
// immediately available bytes, EOF or errors. Never wait on an idle stream
// in the control loop and never replay a partially written assignment.
fn take_idle(pool: &mut VecDeque<Stream>) -> (Option<Stream>, usize) {
    let mut stale = 0;
    while let Some(mut work) = pool.pop_front() {
        if work.read(&mut [0]).now_or_never().is_none() {
            return (Some(work), stale);
        }
        stale += 1;
    }
    (None, stale)
}

struct Proxies<'a> {
    owner: &'a Arc<controls::Lease>,
    internal: bool,
    lifecycle: Option<crate::embedded::Lifecycle>,
    tcp: mpsc::Sender<AcceptedTcp>,
    entries: HashMap<String, Resource>,
    port_slots: Option<Arc<Semaphore>>,
    udp_sources: Arc<crate::udp::Counters>,
    names: Names,
    pool: Pool,
    routes: Routes,
    connect_routes: Routes,
    groups: Groups,
    private: crate::stcp::Listeners,
    user: &'a str,
    cfg: &'a Config,
}

// A listener owns only ingress. Once assigned, a stream belongs to the
// control session and retains its original work connection across CloseProxy.
struct AcceptedTcp {
    socket: tokio::net::TcpStream,
    peer: std::net::SocketAddr,
    dial: Dialer,
    _flow: Option<tokio_util::task::task_tracker::TaskTrackerToken>,
}

impl AcceptedTcp {
    async fn relay(self, _owner: Arc<controls::Lease>, tcp_tls_mux: bool) -> Result<()> {
        use tokio_util::io::InspectWriter;
        self.socket.set_nodelay(true).context("set TCP_NODELAY on public TCP connection")?;
        let (work, _permit, attempt) = self.dial.open(Some(self.peer), Some(self.socket.local_addr()?)).await?;
        let progress = Arc::new(rfrp_native::codec::RelayProgress::default());
        let _active = self.dial.track(self.peer, progress.clone(), attempt)?;
        // Count only successful writes, independently of frp's historical
        // dashboard meter, which still settles exactly once on stream drop.
        let (mut up, mut down) = (0u64, 0u64);
        let mut work = InspectWriter::new(work.compat(), |bytes: &[u8]| {
            up = up.saturating_add(bytes.len() as u64);
            progress.sent(up);
        });
        let mut public = InspectWriter::new(self.socket, |bytes: &[u8]| {
            down = down.saturating_add(bytes.len() as u64);
            progress.received(down);
        });
        let buffers = frp_wire::work_v1::RelayBuffers::tcp(
            self.dial.use_compression, self.dial.use_encryption, tcp_tls_mux,
        );
        tokio::io::copy_bidirectional_with_sizes(
            &mut public, &mut work, buffers.to_tunnel, buffers.from_tunnel,
        ).await?;
        Ok(())
    }
}

async fn accept_tcp(
    listener: Ingress, dial: Dialer, tcp: mpsc::Sender<AcceptedTcp>,
    lifecycle: Option<crate::embedded::Lifecycle>,
) {
    let draining = async {
        match &lifecycle {
            Some(l) => l.draining.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(draining);
    loop {
        let accepted = tokio::select! {
            biased;
            _ = &mut draining => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((socket, peer)) = accepted else { return };
        let request = AcceptedTcp {
            socket, peer, dial: dial.clone(),
            _flow: lifecycle.as_ref().map(|l| l.tasks.token()),
        };
        tokio::select! {
            biased;
            _ = &mut draining => return,
            sent = tcp.send(request) => if sent.is_err() { return },
        }
    }
}

fn optional_string<'a>(msg: &'a Value, key: &str) -> Result<&'a str> {
    match msg.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(v) => v.as_str().with_context(|| format!("invalid {key}")),
    }
}

fn required_str<'a>(msg: &'a Value, key: &str) -> Result<&'a str> {
    msg[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing {key}"))
}

enum Incoming {
    Work(Stream),
    RejectedWork,
    Visitor(Stream, crate::stcp::Admission, Addresses),
}

async fn incoming_header(
    mut inbound: Inbound, run: &str, cfg: &Config, private: &crate::stcp::Listeners, user: &str,
    visitor_slots: &Arc<Semaphore>,
    format: Format,
    principal: Option<&frp_auth::Principal>,
    hooks: Option<&crate::plugins::SessionHooks>,
    lifecycle: Option<&crate::embedded::Lifecycle>,
) -> Result<Incoming> {
    let first = timeout(TIMEOUT, inbound.read_first()).await??;
    let (kind, msg) = (first.kind, first.body);
    let mut stream = inbound.stream;
    if first.negotiation.format.version() != format.version() {
        let (k, body) = if kind == b'v' {
            (b'3', json!({"proxy_name":msg["proxy_name"],"error":"wire protocol mismatch"}))
        } else { (b's', json!({"error":"wire protocol mismatch"})) };
        send_rejection(&mut stream, first.negotiation.format, k, body).await?;
        bail!("connection wire protocol differs from control session");
    }
    if kind == b'v' {
        let name = msg["proxy_name"].as_str().unwrap_or("");
        if lifecycle.is_some_and(|l| l.draining.is_cancelled()) {
            send_rejection(&mut stream, format, b'3',
                json!({"proxy_name":name, "error":"virtual identity is draining"})).await?;
            bail!("virtual identity is draining");
        }
        return match private.admit(&msg, run, user, visitor_slots) {
            Ok(admission) => {
                timeout(TIMEOUT, format.send(&mut stream, b'3', json!({"proxy_name":name}))).await??;
                Ok(Incoming::Visitor(stream, admission, inbound.addresses))
            }
            Err(e) => {
                let reply = json!({"proxy_name":name,
                    "error":client_error(cfg, "register visitor conn error", &e)});
                send_rejection(&mut stream, format, b'3', reply).await?;
                Err(e)
            }
        };
    }
    ensure!(
        kind == b'w',
        "unexpected stream on this session"
    );
    let result: Result<()> = async {
        if msg["run_id"].as_str() != Some(run) {
            bail!("work connection does not match the current session");
        }
        let msg = match hooks.filter(|h| h.handles("NewWorkConn")) {
            Some(h) => h.apply("NewWorkConn", msg).await?,
            None => msg,
        };
        if cfg.auth.additional_scopes.contains(&rfrp_config::compat::AuthScope::NewWorkConns) {
            verify_scoped(&msg, cfg, principal, "NewWorkConn").await?;
        }
        Ok(())
    }.await;
    if let Err(error) = result {
        let reply = json!({"error":client_error(cfg, "invalid NewWorkConn", &error)});
        if let Err(e) = send_rejection(&mut stream, format, b's', reply).await {
            cfg.log.debug(format_args!("work rejection reply failed: {e}"));
        }
        return Ok(Incoming::RejectedWork);
    }
    // yamux 0.14 attaches the stream ACK to its first outbound frame. An idle
    // work stream can wait indefinitely for StartWorkConn, so acknowledge it
    // now without sending any bytes in the frp protocol.
    use futures::AsyncWriteExt;
    if let Stream::Left(mux) = &mut stream {
        timeout(TIMEOUT, mux.write(&[])).await??;
    }
    Ok(Incoming::Work(stream))
}

async fn verify_scoped(msg: &Value, cfg: &Config, principal: Option<&frp_auth::Principal>, operation: &str) -> Result<()> {
    if let Some(verifier) = &cfg.oidc {
        let expected = principal.context("missing OIDC session identity")?;
        let actual = verifier.principal(msg["privilege_key"].as_str().context("missing OIDC token")?).await?;
        ensure!(actual.issuer == expected.issuer, "OIDC issuer differs from this control session");
        ensure!(actual.subject == expected.subject, "OIDC subject differs from this control session");
    } else {
        ensure!(v1::authenticated_message(msg, &cfg.auth.token), "token in {operation} doesn't match token from configuration");
    }
    Ok(())
}

struct Admission {
    run: String,
    target: usize,
    principal: Option<frp_auth::Principal>,
    owner: Arc<controls::Lease>,
}

fn printable(c: char) -> bool {
    use unicode_general_category::{get_general_category, GeneralCategory::*};
    c == ' ' || !matches!(get_general_category(c),
        Control | Format | PrivateUse | Surrogate | Unassigned |
        LineSeparator | ParagraphSeparator | SpaceSeparator)
}

async fn admit_login(login: &Value, cfg: &Config, services: &Services)
    -> Result<(Admission, watch::Receiver<bool>)> {
    let principal = if let Some(verifier) = &cfg.oidc {
        Some(verifier.principal(login["privilege_key"].as_str().context("missing OIDC token")?).await?)
    } else {
        let timestamp = login["timestamp"].as_i64().context("missing timestamp")?;
        ensure!(v1::verify_token(&cfg.auth.token, timestamp, login["privilege_key"].as_str().unwrap_or("")),
                "token in login doesn't match token from configuration");
        None
    };
    validate_metas(login)?;
    let target = negotiated_pool(login, cfg.max_pool_count())?;
    let run = match optional_string(login, "run_id")? {
        "" => format!("{:032x}", rand::random::<u128>()),
        id if id.len() <= 64 && id.chars().all(printable) => id.to_owned(),
        _ => bail!("invalid run id"),
    };
    let user = optional_string(login, "user")?;
    let client = optional_string(login, "client_id")?;
    let client = if client.is_empty() { &run } else { client };
    if let Some(identity) = &services.identity {
        ensure!(user == &*identity.user && !optional_string(login, "client_id")?.is_empty()
            && client == &*identity.client_id, "virtual client identity mismatch");
    }
    let origin = if services.identity.is_some() { controls::Origin::Virtual } else { controls::Origin::Network };
    let (owner, replaced) = timeout(TIMEOUT, services.controls.acquire(&run, user, client,
        principal.as_ref(), origin))
        .await.context("previous control session did not release in time")??;
    Ok((Admission { run, target, principal, owner }, replaced))
}

fn validate_metas(message: &Value) -> Result<()> {
    let metas = &message["metas"];
    ensure!(metas.is_null() || metas.as_object().is_some_and(|m| m.values().all(Value::is_string)),
        "metas must be a map of strings");
    Ok(())
}

fn client_error(cfg: &Config, summary: &str, error: &anyhow::Error) -> String {
    let detail = error.to_string();
    cfg.log.warn(format_args!("frp rejection {summary:?}: {detail:?}"));
    if !cfg.detailed_errors_to_client() { return summary.to_owned(); }
    match error.downcast_ref::<crate::plugins::Refusal>() {
        Some(refusal) => refusal.0.clone(),
        None => detail,
    }
}

async fn send_rejection(stream: &mut Stream, format: Format, kind: u8, reply: Value) -> Result<()> {
    use futures::{AsyncReadExt, AsyncWriteExt};
    timeout(prelogin::REPLY_TIMEOUT, async {
        format.send(stream, kind, reply).await?;
        stream.close().await?;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    // Keep driving yamux while the peer consumes the rejection.
    let _ = timeout(Duration::from_secs(1), stream.read(&mut [0])).await;
    Ok(())
}

#[derive(Clone, Default)]
pub struct Services {
    pub identity: Option<frp_wire::virtual_link::Identity>,
    pub lifecycle: Option<crate::embedded::Lifecycle>,
    pub(super) controls: controls::Controls,
    pub names: Names,
    pub state: admin::State,
    pub routes: Routes,
    pub connect_routes: Routes,
    pub groups: Groups,
    pub private: crate::stcp::Listeners,
    pub direct: DirectSessions,
}

async fn run(
    (mut stream, mut first): (Stream, First), incoming: mpsc::Receiver<Inbound>,
    cfg: &Config, services: Services, link: Link<'_>, peer: std::net::SocketAddr,
    ingress: crate::transport::Ingress,
) -> Result<()> {
    let format = first.negotiation.format;
    let login = &mut first.body;
    let reporting = cfg.rfrp_accept_backend_reports && ingress.encrypted()
        && (cfg.auth.method() == "oidc" || !cfg.auth.token.is_empty())
        && login["rfrp_backend_v1"] == true;
    if let Some(fields) = login.as_object_mut() { fields.remove("rfrp_backend_v1"); }
    let admission = async {
        if cfg.http_plugins.handles("Login") {
            let fields = login.as_object_mut().context("invalid login")?;
            fields.insert("client_address".into(), Value::String(peer.to_string()));
            // The control handshake is lockstep until LoginResp. Both frpc
            // implementations wait for that reply before sending more data.
            // An independent TCP connection has no mux driver to signal EOF.
            let mut unexpected = [0u8; 1];
            *login = tokio::select! {
                biased;
                read = stream.read(&mut unexpected) => {
                    ensure!(read? != 0, "control closed during login");
                    bail!("unexpected control data before LoginResp");
                }
                result = cfg.http_plugins.apply("Login", login.take(), &cfg.log) => result?,
            };
        }
        ensure!(!services.lifecycle.as_ref().is_some_and(|l| l.draining.is_cancelled()), "virtual identity is draining");
        admit_login(login, cfg, &services).await
    };
    let admission = link.wait(admission).await?;
    let (admitted, mut replaced) = match admission {
        Ok(admitted) => admitted,
        Err(err) => {
            let reply = json!({"version": VERSION,
                "error": client_error(cfg, "register control error", &err)});
            let rejection = send_rejection(&mut stream, format, b'1', reply);
            return link.wait(rejection).await?;
        }
    };
    // A successor may request retirement while LoginResp is being written.
    // Complete that bounded write before allowing the successor to take over.
    // Failed writes leave no connected event, metrics or dashboard entry.
    let _lease = admitted.owner.clone();
    ensure!(!*replaced.borrow(), "control replaced during login");
    let routing = match link {
        Link::Direct(owner) => Some(services.direct.insert(&admitted.run, owner)?),
        Link::Multiplexed(gate) => {
            // The peer may send work as soon as it reads LoginResp. The
            // session itself stays unpublished until that reply is flushed.
            gate.admitted()?;
            None
        }
    };
    let mut reply = json!({"version": VERSION, "run_id":admitted.run});
    if reporting { reply["rfrp_backend_v1"] = true.into(); }
    timeout(
        prelogin::REPLY_TIMEOUT,
        format.send(&mut stream, b'1', reply),
    ).await.context("writing login response timed out")??;
    let login = &first.body;
    let client = login["client_id"].as_str().filter(|s| !s.is_empty()).unwrap_or(&admitted.run);
    let client_id: Arc<str> = Arc::from(client);
    let tcp_tls_mux = ingress.tcp_tls_mux();
    let independent_tcp_tls = ingress.independent_tcp_tls();
    let (mut active_session, stats) = services.state.frp_session(&admitted.run, &client_id,
        admitted.target, cfg.max_pool_count(), login, format, first.negotiation.algorithm(), peer, ingress);
    if let Some(route) = &routing {
        route.activate();
    }
    let superseded = tokio::select! {
        biased;
        signal = replaced.changed() => signal.is_ok() && *replaced.borrow(),
        result = serve((stream, first), incoming, cfg, services, client_id, stats,
                       admitted, tcp_tls_mux, independent_tcp_tls, &mut active_session, reporting) => return result,
    };
    if superseded {
        active_session.session_replaced();
    }
    Ok(())
}

async fn serve(
    (stream, first): (Stream, First), mut incoming: mpsc::Receiver<Inbound>,
    cfg: &Config, services: Services, client_id: Arc<str>, stats: Arc<admin::SessionStats>,
    admitted: Admission,
    tcp_tls_mux: bool,
    independent_tcp_tls: bool,
    session: &mut admin::Guard,
    reporting: bool,
) -> Result<()> {
    let Services { names, state, routes, connect_routes, groups, private, lifecycle, identity, .. } = services;
    let format = first.negotiation.format;
    let login = first.body;
    let Admission { run, target, principal, owner: control_owner } = admitted;
    let user = optional_string(&login,"user")?;

    let work_key = v1::stream_key(&cfg.auth.token);
    let (mut reader, mut writer) = first.negotiation.control(stream, &cfg.auth.token, false)?;
    let (frames, mut pending) = mpsc::channel(32);
    let (tx, mut control) = mpsc::channel(1);
    let hooks = cfg.http_plugins.session(user, &run, &login["metas"], &cfg.log);
    let control_hooks = hooks.clone();
    let control_principal = principal.as_ref();
    let reports = reporting.then(admin::backends::Session::default);
    let observations = reports.clone();
    // Reading encrypted frames is not cancellation-safe. One persistent reader
    // owns the cipher state until the session ends. Keep reading while a
    // callback is pending so a control EOF drops that callback promptly,
    // including on independent TCP sockets with no separate mux driver.
    let read_control = async move {
        loop {
            let (kind, req) = reader.receive().await?;
            if kind == frp_wire::session::BACKEND_REPORT {
                if let Some(reports) = &observations { reports.accept(req); }
                continue;
            }
            frames.send((kind, req)).await.context("control processor stopped")?;
        }
    };
    // One processor preserves wire order. Both futures belong to the session,
    // so no detached result can reach a replacement session after disconnect.
    let check_control = async move {
        loop {
            let (kind, mut req) = pending.recv().await.context("control reader stopped")?;
            let report = kind == b'p' && reporting && req["rfrp_backend_v1"] == true;
            if let Some(fields) = req.as_object_mut() { fields.remove("rfrp_backend_v1"); }
            // Keep proxy changes in wire order while the session loop continues
            // serving work streams and visitors during a slow plugin call.
            let mut rejection = None;
            let op = match kind {
                b'p' => "NewProxy",
                b'h' => "Ping",
                _ => "",
            };
            if let Some(hook) = control_hooks.as_ref().filter(|h| h.handles(op)) {
                let name = req["proxy_name"].as_str().unwrap_or("").to_owned();
                match hook.apply(op, req).await {
                    Ok(updated) => req = updated,
                    Err(err) => {
                        req = json!({"proxy_name":name});
                        rejection = Some(err);
                    }
                }
            }
            // Authenticate the final Ping after any plugin mutation, in wire
            // order. A JWKS lookup must not stall unrelated work streams or
            // suspend the session's heartbeat deadline.
            if kind == b'h' && rejection.is_none()
                && cfg.auth.additional_scopes.contains(&rfrp_config::compat::AuthScope::HeartBeats)
            {
                rejection = verify_scoped(&req, cfg, control_principal, "heartbeat").await.err();
            }
            if kind == b'p' {
                if let Some(fields) = req.as_object_mut() {
                    fields.remove("rfrp_backend_v1");
                    if report { fields.insert("rfrp_backend_v1".into(), true.into()); }
                }
            }
            tx.send((kind,req,rejection)).await.context("session closed")?;
        }
    };
    let (requests, mut request_rx) = mpsc::channel(MAX_FLOWS);
    let pool_handle = Pool {
        reports,
        lifecycle: lifecycle.clone(),
        hooks: hooks.clone(),
        format,
        work_key,
        source: crate::work::Source::Frp(requests),
        wait: Duration::from_secs(cfg.user_conn_timeout.max(0) as u64),
        capacity: Arc::new(Semaphore::new(MAX_FLOWS)),
        run: run.clone(),
        client_id,
        state,
    };
    cfg.log.info(format_args!("[{run}] client login success"));
    let (tcp, mut accepted_tcp) = mpsc::channel(MAX_FLOWS);
    let mut tcp_flows = JoinSet::new();
    let mut proxies = Proxies {
        owner: &control_owner,
        internal: identity.is_some(),
        lifecycle: lifecycle.clone(),
        tcp,
        entries: HashMap::new(),
        port_slots: cfg.port_slots(),
        udp_sources: stats.udp_sources.clone(),
        names,
        pool: pool_handle,
        routes,
        connect_routes,
        groups,
        private: private.clone(),
        user,
        cfg,
    };
    let mut pool = VecDeque::new();
    let mut pending = crate::work::waiting::Queue::new(stats.clone());
    let visitor_slots = Arc::new(Semaphore::new(ACTIVE_VISITORS));
    let mut headers = FuturesUnordered::new();
    let mut visitors = JoinSet::new();
    let mut negotiations = FuturesUnordered::new();
    let mut prewarm_remaining = target;
    let mut prewarm_in_flight = 0usize;
    tokio::pin!(read_control, check_control);
    stats.heartbeat.start(cfg.heartbeat_timeout());
    let heartbeat_expired = stats.heartbeat.wait_expired();
    tokio::pin!(heartbeat_expired);
    let draining = || lifecycle.as_ref().is_some_and(|l| l.draining.is_cancelled());
    let mut drain = lifecycle.as_ref();
    loop {
        tokio::select! {
            _ = async { drain.as_ref().unwrap().draining.cancelled().await }, if drain.is_some() => {
                drain = None;
                negotiations.clear();
                proxies.entries.retain(|_, resource| resource.begin_drain());
            }
            // Pace startup requests so a large negotiated pool cannot fill the
            // inbound yamux queue while the session is still asking for work.
            _ = std::future::ready(()), if prewarm_remaining > 0 && prewarm_in_flight < WORK_HEADER_CONCURRENCY => {
                timeout(TIMEOUT, writer.send(b'r', json!({}))).await??;
                prewarm_remaining -= 1;
                prewarm_in_flight += 1;
            }
            result = &mut read_control => return result,
            result = &mut check_control => return result,
            Some(request) = accepted_tcp.recv() => {
                // Reap completed tasks even when a burst wins the select repeatedly.
                while tcp_flows.len() >= MAX_FLOWS && tcp_flows.try_join_next().is_some() {}
                if tcp_flows.len() < MAX_FLOWS && !draining() && request.dial.alive.has_changed().is_ok() {
                    if proxies.entries.get(&request.dial.name).is_some_and(|proxy|
                        request.dial.registration.get().is_some_and(|r| r.id == proxy.active.id())) {
                        tcp_flows.spawn(request.relay(control_owner.clone(), tcp_tls_mux));
                    }
                }
            }
            Some(done) = tcp_flows.join_next(), if !tcp_flows.is_empty() => {
                match done {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => cfg.log.debug(format_args!("TCP stream ended: {error:#}")),
                    Err(error) => cfg.log.error(format_args!("TCP task failed: {error}")),
                }
            }
            msg = control.recv() => {
                let (kind, req, rejection) = msg.context("control closed")?;
                match kind {
                    b'i' | b'n' if draining() => {
                        let response = crate::xtcp::reply(&req, Err(anyhow::anyhow!("virtual identity is draining")),
                                                           cfg.detailed_errors_to_client());
                        timeout(TIMEOUT, response.send(&mut writer)).await??;
                    }
                    b'i' if negotiations.len() < crate::xtcp::PER_SESSION => {
                        let registry = &private;
                        negotiations.push(async move {
                            let result = crate::xtcp::visit(registry, user, &req).await;
                            crate::xtcp::reply(&req, result, cfg.detailed_errors_to_client())
                        });
                    }
                    b'i' | b'n' => {
                        let result = if kind == b'n' {
                            req["proxy_name"].as_str()
                                .and_then(|name| proxies.entries.get(name))
                                .and_then(|resource| resource.active.xtcp_feedback())
                                .context("XTCP response does not match its registered provider")
                                .and_then(|feedback| private.rendezvous.answer(&req, &run, feedback))
                        } else {
                            Err(anyhow::anyhow!("too many pending XTCP requests"))
                        };
                        let response = crate::xtcp::reply(&req, result, cfg.detailed_errors_to_client());
                        timeout(TIMEOUT, response.send(&mut writer)).await??;
                    }
                    b'6' => {
                        if let Some((success, mode, index)) = private.rendezvous.report(&req, &run) {
                            cfg.log.debug(format_args!("XTCP feedback accepted: success={success} mode={mode} index={index}"));
                        }
                    }
                    b'p' => {
                        let name = req["proxy_name"].as_str().unwrap_or("");
                        let plugin_failed = rejection.is_some();
                        let registration = match rejection {
                            Some(err) => Err(err),
                            None => proxies.register(&req).await,
                        };
                        let response = match registration {
                            Ok(remote) => {
                                stats.registrations.accepted();
                                json!({"proxy_name":name,"remote_addr":remote})
                            }
                            Err(err) => {
                                stats.registrations.rejected(name, plugin_failed, &err);
                                let summary = format!("new proxy [{name}] error");
                                let reason = client_error(cfg, &summary, &err);
                                let reply = json!({"proxy_name":name, "error":reason});
                                // JSON escaping can expand a plugin refusal beyond
                                // the frame budget even with a bounded raw reason.
                                if format.frame(b'2', reply.clone()).is_ok() { reply }
                                else { json!({"proxy_name":name,"error":"new proxy error"}) }
                            }
                        };
                        timeout(TIMEOUT, writer.send(b'2', response)).await??;
                    }
                    b'c' => {
                        let name = required_str(&req, "proxy_name")?;
                        if let Some(resource) = proxies.entries.remove(name) {
                            resource.withdraw().await;
                            stats.registrations.withdrawn();
                        }
                    }
                    b'h' => {
                        stats.heartbeat.record(rejection.is_none());
                        let pong = if let Some(error) = rejection {
                            json!({"error":client_error(cfg, "invalid ping", &error)})
                        } else {
                            json!({})
                        };
                        timeout(TIMEOUT, writer.send(b'4', pong)).await??;
                    }
                    _ => bail!("unsupported v1 control message"),
                }
            }
            Some(response) = negotiations.next(), if !negotiations.is_empty() => {
                timeout(TIMEOUT, response.send(&mut writer)).await??;
            }
            item = incoming.recv(), if headers.len() < WORK_HEADER_CONCURRENCY => {
                headers.push(incoming_header(item.context("mux closed")?, &run, cfg, &private, user, &visitor_slots,
                                             format, principal.as_ref(), hooks.as_deref(), lifecycle.as_ref()));
            }
            Some(item) = headers.next(), if !headers.is_empty() => {
                let stream = match item {
                    Ok(Incoming::Visitor(stream, admission, endpoints)) => {
                        if draining() { continue; }
                        visitors.spawn(admission.relay(stream, endpoints.0, endpoints.1, format, lifecycle.clone()));
                        continue;
                    }
                    Ok(Incoming::RejectedWork) => {
                        // This attempt consumed a startup slot, but cannot
                        // satisfy a waiting visitor. Continue the finite
                        // warmup budget without retrying rejected messages.
                        prewarm_in_flight = prewarm_in_flight.saturating_sub(1);
                        stats.rejected();
                        continue;
                    }
                    Err(_) => continue,
                    Ok(Incoming::Work(stream)) => stream,
                };
                prewarm_in_flight = prewarm_in_flight.saturating_sub(1);
                if let Some(stream) = pending.offer(stream) {
                    if pool.len() < target + POOL_HEADROOM {
                        pool.push_back(stream);
                        stats.idle(pool.len());
                    }
                } else {
                    // Replenish only after delivering to an active waiter.
                    timeout(TIMEOUT,writer.send(b'r',json!({}))).await??;
                }
            }
            Some(done) = visitors.join_next(), if !visitors.is_empty() => {
                if draining() && done.as_ref().is_err_and(|e| e.is_cancelled()) { continue; }
                if let Err(err) = done? {
                    cfg.log.warn(format_args!("private proxy relay ended: {err}"));
                }
            }
            Some(request)=request_rx.recv()=>{
                if request.stream.is_closed(){continue;}
                let (available, stale) = take_idle(&mut pool);
                if stale != 0 {
                    // An empty-pool assignment already replenishes one slot.
                    // Pace additional replacements through the startup budget.
                    let lost = stale.saturating_sub(usize::from(available.is_none()));
                    prewarm_remaining = (prewarm_remaining + lost).min(target);
                    stats.stale(stale, pool.len() + usize::from(available.is_some()));
                }
                if let Some(stream) = available {
                    if let Err(unused)=request.stream.send(stream) {pool.push_front(unused);continue;}
                    stats.hit(pool.len());
                    // Give the assigned stream a chance to run before requesting a new TLS socket.
                    if independent_tcp_tls {
                        tokio::task::yield_now().await;
                    }
                    timeout(TIMEOUT,writer.send(b'r',json!({}))).await??;
                } else {
                    timeout(TIMEOUT,writer.send(b'r',json!({}))).await??;
                    let ticket = pending.enqueue(request.stream, proxies.pool.wait);
                    let _ = request.requested.send(ticket);
                }
            }
            _ = &mut heartbeat_expired => {
                session.heartbeat_timeout();
                bail!("heartbeat timeout");
            }
        }
    }
}

//! SSH is an ingress for one mapping. Only forwarded-tcpip channels carry
//! application bytes. No client-provided command is ever run on the host.
mod command;
mod keys;
pub(crate) mod native;
use super::*;
pub(crate) use keys::Settings;
use rfssh::{
    forwarding::{ForwardLease, ForwardRequest, ForwardTable},
    identity::KeyPair,
    Capacity, Channel, ChannelEvent, ChannelKind, Connection, Incoming, Limits, Policy, Request,
    Server, ServerAuth, SourceLimits,
};
use std::{net::SocketAddr, path::PathBuf};
use subtle::ConstantTimeEq;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
};
use tokio_util::{compat::TokioAsyncReadCompatExt, sync::CancellationToken};
use zeroize::Zeroizing;

type Lease = ForwardLease<()>;
const MAX_SESSIONS: usize = 32;

pub(crate) struct Listener {
    listener: TcpListener,
    host: Value,
    login: Login,
}

fn transport(
    host: &KeyPair,
    auth: ServerAuth,
    capacity: Capacity,
    handshake: Duration,
) -> rfssh::server::ServerBuilder {
    let limits = Limits {
        // A healthy idle reverse tunnel stays open. Keepalives detect dead peers.
        idle: None,
        handshake,
        max_channels: MAX_FLOWS + 1,
        max_opening: MAX_FLOWS,
        ..Limits::gateway()
    };
    Server::builder()
        .host_key(host)
        .authentication(auth.attempts(4))
        .policy(Policy::modern().with_rsa(true).with_ecdsa(true))
        .limits(limits)
        .capacity(capacity)
}

#[derive(Clone)]
enum Login {
    Keys {
        host: KeyPair,
        path: PathBuf,
        capacity: Capacity,
    },
    Token(Server),
}

impl Login {
    async fn accept(self, stream: TcpStream) -> Result<(Connection, Option<Authorized>)> {
        match self {
            Self::Token(server) => {
                let peer = stream.peer_addr()?;
                Ok((server.for_source(peer.ip()).accept(stream).await?, None))
            }
            Self::Keys {
                host,
                path,
                capacity,
            } => {
                // Each login sees one complete snapshot. Rotation never changes
                // the identity of an already authenticated session.
                let (auth, mut entries) =
                    tokio::task::spawn_blocking(move || keys::authorized(&path)).await??;
                let conn = transport(&host, auth, capacity, TIMEOUT)
                    .build()?
                    .accept(stream)
                    .await?;
                let fingerprint = conn
                    .principal()
                    .and_then(|p| p.fingerprint.as_deref())
                    .context("SSH public key required")?;
                let entry = entries
                    .remove(fingerprint)
                    .context("unregistered SSH public key")?;
                let assigned = Authorized {
                    user: entry.user,
                    key: keys::client_identity(&entry.algorithm, fingerprint),
                };
                Ok((conn, Some(assigned)))
            }
        }
    }
}

impl Listener {
    pub(crate) fn host_identity(&self) -> Value {
        self.host.clone()
    }

    pub(crate) async fn bind(cfg: &Config) -> Result<Self> {
        let settings = cfg.ssh_tunnel_gateway.clone();
        let key = tokio::task::spawn_blocking(move || settings.host_key()).await??;
        let host = keys::public_identity(&key.public_identity());
        let capacity = Capacity::new(MAX_SESSIONS, MAX_SESSIONS, MAX_SESSIONS * (MAX_FLOWS + 1))?;
        let login = if let Some(path) = cfg.ssh_tunnel_gateway.authorized() {
            Login::Keys {
                host: key,
                path: path.to_owned(),
                capacity,
            }
        } else {
            let token = Zeroizing::new(cfg.auth.token.clone());
            let auth = ServerAuth::password_fn(move |user, supplied| {
                user == "v0" && bool::from(token.as_slice().ct_eq(supplied))
            })
            .banner(
                "Enter the frp token at the SSH password prompt. Do not pass -t or --token.\r\n",
            );
            // Interactive users need time to check the fingerprint and paste the token.
            let server = transport(&key, auth, capacity, Duration::from_secs(60))
                .source_limits(SourceLimits::default())
                .build()?;
            Login::Token(server)
        };
        let listener = TcpListener::bind((cfg.bind_addr, cfg.ssh_tunnel_gateway.bind_port))
            .await
            .context("bind sshTunnelGateway.bindPort")?;
        cfg.log.info(format_args!(
            "SSH gateway listening on {}",
            listener.local_addr()?
        ));
        Ok(Self {
            listener,
            host,
            login,
        })
    }

    pub(crate) async fn serve(
        self,
        cfg: Arc<Config>,
        services: Services,
        capacity: Arc<Semaphore>,
    ) -> Result<()> {
        let slots = Arc::new(Semaphore::new(MAX_SESSIONS));
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                Some(exit) = tasks.join_next(), if !tasks.is_empty() => {
                    if exit.is_err() { cfg.log.warn(format_args!("SSH session task stopped")); }
                }
                pair = crate::accept_tcp(&self.listener, &cfg.log) => {
                    let (stream, peer) = pair?;
                    let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                    let (login, cfg, services, capacity) =
                        (self.login.clone(), cfg.clone(), services.clone(), capacity.clone());
                    tasks.spawn(async move {
                        let _slot = slot;
                        if connection(stream, peer, login, &cfg, services, capacity).await.is_err() {
                            // Keep SSH payloads and plugin rejection text out of logs.
                            cfg.log.debug(format_args!("SSH connection ended from {peer}"));
                        }
                    });
                }
            }
        }
    }
}

struct Authorized {
    user: String,
    key: Value,
}

struct Start {
    forward: Lease,
    declaration: String,
    assigned: Option<Authorized>,
}

// SSH permits the session and remote forward to arrive in either order.
// The exec payload is a bounded frp declaration, never a shell command.
async fn declaration(
    conn: &mut Connection,
    table: &mut ForwardTable,
) -> Result<(Channel, Lease, String)> {
    let mut control: Option<Channel> = None;
    let mut forward = None;
    let mut command = None;
    while forward.is_none() || command.is_none() {
        tokio::select! {
            incoming = conn.incoming() => match incoming.context("SSH connection closed")? {
                Incoming::Channel(open) if open.kind == ChannelKind::Session && control.is_none() => {
                    control = Some(open.accept()?);
                }
                Incoming::Channel(open) => open.reject()?,
                Incoming::Global(global) => {
                    let Ok(request) = ForwardRequest::parse(global) else { continue };
                    if request.is_cancel() {
                        if table.cancel(request).is_ok() { bail!("SSH forwarding cancelled"); }
                        continue;
                    }
                    let Some(port) = request.endpoint().port() else { continue };
                    if forward.is_some() || port == 0 {
                        request.reject()?;
                        continue;
                    }
                    forward = Some(table.approve(request, port, ())?);
                }
            },
            event = async { control.as_mut()?.next_event().await }, if control.is_some() => {
                match event {
                    Some(ChannelEvent::Request(req)) => {
                        if let Request::Exec(data) = &req.request {
                            if command.is_none() && data.len() <= 10_240 {
                                command = Some(std::str::from_utf8(data)?.to_owned());
                                req.respond(true)?;
                                continue;
                            }
                        }
                        req.respond(false)?;
                    }
                    None | Some(ChannelEvent::Closed) => bail!("SSH command channel closed"),
                    _ => {}
                }
            }
        }
    }
    Ok((
        control.context("SSH session required")?,
        forward.context("SSH forward required")?,
        command.context("SSH declaration required")?,
    ))
}

async fn wait_for_cancel(conn: &mut Connection, table: &mut ForwardTable) -> Result<()> {
    while let Some(input) = conn.incoming().await {
        match input {
            Incoming::Channel(open) => open.reject()?,
            Incoming::Global(global) => {
                let Ok(request) = ForwardRequest::parse(global) else {
                    continue;
                };
                if request.is_cancel() && table.cancel(request).is_ok() {
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn connection(
    stream: TcpStream,
    peer: SocketAddr,
    login: Login,
    cfg: &Config,
    services: Services,
    capacity: Arc<Semaphore>,
) -> Result<()> {
    stream.set_nodelay(true)?;
    let (mut conn, assigned) = login.accept(stream).await?;
    let mut table = ForwardTable::new(&conn)?.with_limit(1);
    let (mut control, forward, declaration) =
        timeout(TIMEOUT, declaration(&mut conn, &mut table)).await??;
    let start = Start {
        forward,
        declaration,
        assigned,
    };
    let result = tokio::select! {
        stopped = wait_for_cancel(&mut conn, &mut table) => return stopped,
        result = publish(start, peer, cfg, services, &mut control, capacity) => result,
    };
    if !conn.is_closed() {
        let (status, message) = if result.is_ok() {
            (0, command::HELP)
        } else {
            (1, "SSH proxy rejected. Check options and port policy. Supply credentials at SSH login only.\n")
        };
        let finish = async {
            control.write_all(message.as_bytes()).await?;
            control.notify(Request::ExitStatus(status))?;
            control.shutdown().await?;
            control.close().await
        };
        let _ = timeout(Duration::from_secs(1), finish).await;
    }
    result
}

pub(crate) struct Forward {
    lease: Lease,
    pub(crate) stopped: CancellationToken,
    pub(crate) work_token: Option<Zeroizing<Vec<u8>>>,
}

impl Forward {
    pub(crate) async fn open(&self, peer: Option<SocketAddr>) -> Result<Stream> {
        let peer = peer.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
        let io: frp_wire::websocket::BoxedIo = Box::new(self.lease.open(peer).await?);
        Ok(Stream::Right(io.compat()))
    }
}

async fn publish(
    start: Start,
    peer: SocketAddr,
    cfg: &Config,
    services: Services,
    control: &mut Channel,
    capacity: Arc<Semaphore>,
) -> Result<()> {
    let user = start.assigned.as_ref().map(|a| a.user.as_str());
    let Some(command) = command::parse(&start.declaration, user)? else {
        return Ok(());
    };
    let key_auth = start.assigned.is_some();
    ensure!(
        key_auth == cfg.ssh_tunnel_gateway.authorized().is_some(),
        "SSH auth method mismatch"
    );
    let _slot = capacity.try_acquire_owned()?;
    let mut login = json!({"version":VERSION, "user":command.user,"client_id":command.client,
        "client_address":peer.to_string(), "client_spec":{"type":"ssh-tunnel","always_auth_pass":key_auth}});
    if !key_auth {
        v1::sign_token_message(&mut login, &cfg.auth.token)?;
    }
    if cfg.http_plugins.handles("Login") {
        login = cfg.http_plugins.apply("Login", login, &cfg.log).await?;
        ensure!(
            optional_string(&login, "user")? == command.user
                && optional_string(&login, "client_id")? == command.client,
            "changed SSH identity"
        );
        if !key_auth {
            ensure!(
                v1::authenticated_message(&login, &cfg.auth.token),
                "invalid login"
            );
        }
    }
    validate_metas(&login)?;
    // The run ID and key-auth decision are local. A wire Login can never
    // select this path by supplying client_spec or a plugin-assigned run ID.
    let run = format!("{:032x}", rand::random::<u128>());
    let client: Arc<str> = if command.client.is_empty() {
        run.as_str()
    } else {
        &command.client
    }
    .into();
    let (owner, _replaced) = timeout(
        TIMEOUT,
        services
            .controls
            .acquire(&run, &command.user, &client, None, controls::Origin::Ssh),
    )
    .await??;
    let _session =
        services
            .state
            .ssh_session(&run, &client, &login, peer, start.assigned.map(|a| a.key));
    let lifecycle = crate::embedded::Lifecycle::default();
    let _cancel = lifecycle.stopped.clone().drop_guard();
    let hooks = cfg
        .http_plugins
        .session(&command.user, &run, &login["metas"], &cfg.log);
    let mut proxy = command.proxy;
    let name = required_str(&proxy, "proxy_name")?.to_owned();
    let kind = required_str(&proxy, "proxy_type")?.to_owned();
    if let Some(hook) = hooks.as_ref().filter(|h| h.handles("NewProxy")) {
        proxy = hook.apply("NewProxy", proxy).await?;
        ensure!(
            proxy["proxy_name"] == name
                && proxy["proxy_type"] == kind
                && !proxy["use_encryption"].as_bool().unwrap_or(false)
                && !proxy["use_compression"].as_bool().unwrap_or(false),
            "unsupported SSH proxy mutation"
        );
    }
    let sign_work = !key_auth
        && cfg.http_plugins.handles("NewWorkConn")
        && cfg
            .auth
            .additional_scopes
            .contains(&rfrp_config::compat::AuthScope::NewWorkConns);
    let link = Forward {
        lease: start.forward,
        stopped: lifecycle.stopped.clone(),
        work_token: sign_work.then(|| Zeroizing::new(cfg.auth.token.clone())),
    };
    let (tcp, mut accepted) = mpsc::channel(MAX_FLOWS);
    let mut proxies = Proxies {
        owner: &owner,
        internal: true,
        lifecycle: Some(lifecycle.clone()),
        entries: HashMap::new(),
        port_slots: cfg.port_slots(),
        udp_sources: Arc::default(),
        tcp,
        names: services.names,
        routes: services.routes,
        connect_routes: services.connect_routes,
        groups: services.groups,
        private: services.private,
        user: &command.user,
        cfg,
        pool: Pool {
            reports: None,
            lifecycle: Some(lifecycle.clone()),
            hooks,
            format: Format::V1,
            work_key: [0; 16],
            source: crate::work::Source::Ssh(Arc::new(link)),
            wait: Duration::from_secs(cfg.user_conn_timeout.max(0) as u64),
            capacity: Arc::new(Semaphore::new(MAX_FLOWS)),
            state: services.state,
            run,
            client_id: client,
        },
    };
    let remote = timeout(TIMEOUT, proxies.register(&proxy)).await??;
    let text = format!("\nfrp (via SSH) (Ctrl+C to quit)\n\nUser: {}\nProxyName: {name}\nType: {kind}\nRemoteAddress: {remote}\n", command.user);
    timeout(TIMEOUT, control.write_all(text.as_bytes())).await??;
    let mut flows = JoinSet::new();
    loop {
        tokio::select! {
            event = control.next_event() => match event {
                None | Some(ChannelEvent::Closed) => return Ok(()),
                Some(ChannelEvent::Request(req)) => req.respond(false)?,
                _ => {}
            },
            _ = lifecycle.stopped.cancelled() => return Ok(()),
            Some(request) = accepted.recv() => {
                while flows.len() >= MAX_FLOWS && flows.try_join_next().is_some() {}
                if flows.len() < MAX_FLOWS { flows.spawn(request.relay(owner.clone(), false)); }
            }
            Some(result) = flows.join_next(), if !flows.is_empty() => {
                if result?.is_err() { cfg.log.debug(format_args!("SSH work stream closed")); }
            }
        }
    }
}

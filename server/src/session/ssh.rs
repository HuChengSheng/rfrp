//! SSH is an ingress for one mapping. Only forwarded-tcpip channels carry
//! application bytes. No client-provided command is ever run on the host.
mod command;
mod keys;
pub(crate) mod native;
use super::*;
pub(crate) use keys::Settings;
use russh::{
    server::{self, Auth, Handle, Session},
    Channel, ChannelId, MethodKind, MethodSet,
};
use std::{net::SocketAddr, path::PathBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::{compat::TokioAsyncReadCompatExt, sync::CancellationToken};

pub(crate) struct Listener {
    listener: TcpListener,
    server: Arc<server::Config>,
}

fn transport(key: russh::keys::PrivateKey, methods: MethodSet) -> Arc<server::Config> {
    Arc::new(server::Config {
        keys: vec![key],
        methods,
        max_auth_attempts: 4,
        auth_rejection_time_initial: Some(Duration::ZERO),
        inactivity_timeout: Some(Duration::from_secs(120)),
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        window_size: 256 * 1024,
        channel_buffer_size: 16,
        ..Default::default()
    })
}

impl Listener {
    pub(crate) fn host_identity(&self) -> Value {
        keys::public_identity(self.server.keys[0].public_key())
    }

    pub(crate) async fn bind(cfg: &Config) -> Result<Self> {
        let settings = cfg.ssh_tunnel_gateway.clone();
        let mut methods = MethodSet::empty();
        if settings.authorized().is_some() {
            methods.push(MethodKind::PublicKey);
        } else {
            ensure!(
                cfg.auth.method() == "token" && !cfg.auth.token.is_empty(),
                "SSH gateway requires a nonempty token or authorizedKeysFile"
            );
            methods.push(MethodKind::None);
        }
        let key = tokio::task::spawn_blocking(move || settings.host_key()).await??;
        let server = transport(key, methods);
        let listener = TcpListener::bind((cfg.bind_addr, cfg.ssh_tunnel_gateway.bind_port))
            .await
            .context("bind sshTunnelGateway.bindPort")?;
        cfg.log.info(format_args!(
            "SSH gateway listening on {}",
            listener.local_addr()?
        ));
        Ok(Self {
            listener,
            server,
        })
    }

    pub(crate) async fn serve(
        self,
        cfg: Arc<Config>,
        services: Services,
        capacity: Arc<Semaphore>,
    ) -> Result<()> {
        let slots = Arc::new(Semaphore::new(32));
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                Some(exit) = tasks.join_next(), if !tasks.is_empty() => {
                    if exit.is_err() { cfg.log.warn(format_args!("SSH session task stopped")); }
                }
                pair = crate::accept_tcp(&self.listener, &cfg.log) => {
                    let (stream, peer) = pair?;
                    let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                    let (server, cfg, services, capacity) =
                        (self.server.clone(), cfg.clone(), services.clone(), capacity.clone());
                    tasks.spawn(async move {
                        let _slot = slot;
                        if connection(stream, peer, server, &cfg, services, capacity).await.is_err() {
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
    channel: ChannelId,
    forward: (String, u32),
    declaration: String,
    assigned: Option<Authorized>,
}

struct Handler {
    keys: Option<PathBuf>,
    assigned: Option<Authorized>,
    start: Option<oneshot::Sender<Start>>,
    session: Option<ChannelId>,
    forward: Option<(String, u32)>,
    declaration: Option<String>,
    done: CancellationToken,
}

impl Handler {
    fn ready(&mut self) {
        if let (Some(channel), Some(forward), Some(_)) =
            (self.session, &self.forward, &self.declaration)
        {
            if let Some(tx) = self.start.take() {
                let _ = tx.send(Start {
                    channel,
                    forward: forward.clone(),
                    declaration: self.declaration.take().unwrap(),
                    assigned: self.assigned.take(),
                });
            }
        }
    }
}

impl server::Handler for Handler {
    type Error = anyhow::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth> {
        Ok(if self.keys.is_none() {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_publickey(
        &mut self,
        _: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth> {
        let Some(path) = self.keys.clone() else {
            return Ok(Auth::reject());
        };
        let offered = key.public_key.clone();
        let user = tokio::task::spawn_blocking(move || keys::authorized(&path, Some(&offered))).await??;
        self.assigned = user.map(|user| {
            let mut identity = keys::public_identity(key.public_key);
            identity["signature"] = key.algorithm.as_str().into();
            Authorized { user, key: identity }
        });
        Ok(if self.assigned.is_some() {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn tcpip_forward(&mut self, host: &str, port: &mut u32, _: &mut Session) -> Result<bool> {
        if self.forward.is_some()
            || host.len() > 255
            || !host.chars().all(printable)
            || !(1..=65535).contains(port)
        {
            return Ok(false);
        }
        self.forward = Some((host.to_owned(), *port));
        self.ready();
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        host: &str,
        port: u32,
        _: &mut Session,
    ) -> Result<bool> {
        let matched = self
            .forward
            .as_ref()
            .is_some_and(|(h, p)| h == host && *p == port);
        if matched {
            self.done.cancel();
        }
        Ok(matched)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<()> {
        if self.session.is_none() {
            self.session = Some(channel.id());
            reply.accept().await;
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<()> {
        if self.session != Some(id)
            || self.start.is_none()
            || self.declaration.is_some()
            || data.len() > 10_240
        {
            session.channel_failure(id)?;
            return Ok(());
        }
        self.declaration = Some(std::str::from_utf8(data)?.to_owned());
        session.channel_success(id)?;
        self.ready();
        Ok(())
    }

    async fn shell_request(&mut self, id: ChannelId, session: &mut Session) -> Result<()> {
        session.channel_failure(id)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        _: &str,
        session: &mut Session,
    ) -> Result<()> {
        session.channel_failure(id)?;
        Ok(())
    }

    async fn channel_close(&mut self, id: ChannelId, _: &mut Session) -> Result<()> {
        if self.session == Some(id) {
            self.done.cancel();
        }
        Ok(())
    }
}

async fn connection(
    stream: TcpStream,
    peer: SocketAddr,
    server: Arc<server::Config>,
    cfg: &Config,
    services: Services,
    capacity: Arc<Semaphore>,
) -> Result<()> {
    stream.set_nodelay(true)?;
    let done = CancellationToken::new();
    let (tx, rx) = oneshot::channel();
    let handler = Handler {
        keys: cfg.ssh_tunnel_gateway.authorized().map(PathBuf::from),
        assigned: None,
        start: Some(tx),
        session: None,
        forward: None,
        declaration: None,
        done: done.clone(),
    };
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let (handle, driver) =
        tokio::time::timeout_at(deadline, server::start_stream(server, stream, handler)).await??;
    tokio::pin!(driver);
    let start = tokio::select! {
        biased;
        _ = done.cancelled() => return Ok(()),
        result = &mut driver => return result,
        request = tokio::time::timeout_at(deadline, rx) => request??,
    };
    let channel = start.channel;
    let result = tokio::select! {
        biased;
        _ = done.cancelled() => return Ok(()),
        result = &mut driver => return result,
        result = publish(start, peer, cfg, services, &handle, capacity) => result,
    };
    let (status, message) = if result.is_ok() {
        (0, command::HELP)
    } else {
        (
            1,
            "SSH proxy request rejected. Check credentials, options and port policy.\n",
        )
    };
    // Drive the transport until the client receives the final status or leaves.
    let finish = async {
        let _ = handle.data(channel, message.as_bytes()).await;
        let _ = handle.exit_status_request(channel, status).await;
        let _ = handle.eof(channel).await;
        let _ = handle.close(channel).await;
        done.cancelled().await;
    };
    tokio::select! {
        _ = &mut driver => {}
        _ = timeout(Duration::from_secs(1), finish) => {}
    }
    result
}

pub(crate) struct Forward {
    handle: Handle,
    host: String,
    port: u32,
    pub(crate) stopped: CancellationToken,
    pub(crate) work_token: Option<Vec<u8>>,
}

impl Forward {
    pub(crate) async fn open(&self, peer: Option<SocketAddr>) -> Result<Stream> {
        let peer = peer.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
        let channel = self
            .handle
            .channel_open_forwarded_tcpip(
                self.host.clone(),
                self.port,
                peer.ip().to_string(),
                u32::from(peer.port()),
            )
            .await?;
        let io: frp_wire::websocket::BoxedIo = Box::new(channel.into_stream());
        Ok(Stream::Right(io.compat()))
    }
}

async fn publish(
    start: Start,
    peer: SocketAddr,
    cfg: &Config,
    services: Services,
    handle: &Handle,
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
    if !key_auth {
        use subtle::ConstantTimeEq;
        ensure!(
            cfg.auth.method() == "token"
                && !cfg.auth.token.is_empty()
                && bool::from(cfg.auth.token.as_slice().ct_eq(command.token.as_bytes())),
            "invalid token"
        );
    }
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
    let _session = services.state.ssh_session(&run, &client, &login, peer, start.assigned.map(|a| a.key));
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
        handle: handle.clone(),
        host: start.forward.0,
        port: start.forward.1,
        stopped: lifecycle.stopped.clone(),
        work_token: sign_work.then(|| command.token.into_bytes()),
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
    timeout(TIMEOUT, handle.data(start.channel, text.into_bytes()))
        .await?
        .map_err(|_| anyhow::anyhow!("SSH command channel closed"))?;
    let mut flows = JoinSet::new();
    loop {
        tokio::select! {
            _ = lifecycle.stopped.cancelled() => bail!("SSH channel open timeout"),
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

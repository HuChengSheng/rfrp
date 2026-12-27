//! OpenSSH -N -R. No shell or exec session is required or accepted.
//! A session owns its forwarding leases, bindings and active relays.
use super::{keys, transport, Lease, MAX_FLOWS};
use crate::admin;
use anyhow::{ensure, Context, Result};
use futures::{stream::FuturesUnordered, StreamExt};
use rfrp_native::{
    codec::RelayProgress,
    config::ServerConfig,
    diagnostics::Fields,
    session::{SshBinding, SshRequest, SshRoutes},
};
use rfssh::{
    forwarding::{Endpoint, ForwardRequest, ForwardTable},
    Connection, Incoming, Server, ServerAuth,
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use std::{
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};
use tokio_stream::StreamMap;

const MAX_CONNECTIONS: usize = 64;
const MAX_ACTIVE: usize = 1024;
const DEADLINE: Duration = Duration::from_secs(10);

type Users = Arc<HashMap<String, String>>;

pub(crate) struct Gateway {
    config_file: PathBuf,
    listen: SocketAddr,
    server: Server,
    host: Value,
    users: Users,
}

impl Gateway {
    pub(crate) fn load(cfg: &ServerConfig, path: &Path) -> Result<Option<Self>> {
        let Some(settings) = &cfg.ssh else {
            return Ok(None);
        };
        let location = |field: &str| {
            rfrp_config::discovery::read(path)
                .ok()
                .map(zeroize::Zeroizing::new)
                .map(|input| rfrp_config::diagnostic::field(path, &input, field))
                .unwrap_or_else(|| format!("{} [{field}]", path.display()))
        };
        let host = keys::host(&settings.host_key_file).with_context(|| {
            format!(
                "{} expected an unencrypted OpenSSH host private key in {:?}",
                location("ssh.host_key_file"),
                settings.host_key_file
            )
        })?;
        let mut users = HashMap::new();
        let mut auth = ServerAuth::default();
        let mut fingerprints = HashSet::from([host.fingerprint()]);
        for (index, grant) in settings.users.iter().enumerate() {
            let key_field = || location(&format!("ssh.users[{index}].public_key_file"));
            let key = keys::single_key(&grant.public_key_file).with_context(|| {
                format!(
                    "{} expected one OpenSSH public key in {:?}",
                    key_field(),
                    grant.public_key_file
                )
            })?;
            ensure!(
                fingerprints.insert(key.fingerprint()),
                "{} duplicates a user or host key. Assign a separate key to each SSH identity",
                key_field()
            );
            users.insert(grant.name.clone(), key.algorithm());
            auth = auth.authorize(&grant.name, key);
        }
        Ok(Some(Self {
            config_file: path.to_owned(),
            listen: settings.listen,
            host: keys::public_identity(&host.public_identity()),
            server: transport(
                &host,
                auth,
                rfssh::Capacity::new(MAX_CONNECTIONS, MAX_CONNECTIONS, MAX_ACTIVE)?,
                DEADLINE,
            )
            .build()?,
            users: Arc::new(users),
        }))
    }

    pub(crate) fn describe(&self, info: &mut Value) {
        info["ssh"] = json!({"listen":self.listen,"users":self.users.len(),"auth":"publickey"});
        info["sshHostKey"] = self.host.clone();
    }

    pub(crate) async fn bind(self) -> Result<Listener> {
        let socket = TcpListener::bind(self.listen).await.map_err(|err| {
            rfrp_config::diagnostic::bind(&self.config_file, "ssh.listen", self.listen, err)
        })?;
        Ok(Listener {
            socket,
            gateway: self,
        })
    }
}

pub(crate) struct Listener {
    socket: TcpListener,
    gateway: Gateway,
}

pub(crate) async fn serve(
    listener: Option<Listener>,
    state: admin::State,
    routes: SshRoutes,
) -> Result<()> {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    let mut sessions = JoinSet::<Result<()>>::new();
    let capacity = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let flows = Arc::new(Semaphore::new(MAX_ACTIVE));
    loop {
        tokio::select! {
            Some(done)=sessions.join_next(), if !sessions.is_empty()=>{
                match done {
                    Err(_) => state.native_log().warn("ssh_task_stopped",Fields::code("session_task")),
                    Ok(Err(_)) => state.native_log().event(rfrp_native::diagnostics::Level::Debug,"ssh_session_ended",Fields::code("transport_closed")),
                    Ok(Ok(())) => {}
                }
            }
            pair=listener.socket.accept()=>{
                let (socket,peer)=match pair {
                    Ok(pair)=>pair,
                    Err(error) if matches!(error.kind(),std::io::ErrorKind::InvalidInput|std::io::ErrorKind::NotConnected)=>return Err(error.into()),
                    Err(_)=>{
                        state.native_log().warn("ssh_accept_failed",Fields::code("listener"));
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Ok(slot)=capacity.clone().try_acquire_owned() else {continue};
                let server=listener.gateway.server.clone();
                let users=listener.gateway.users.clone();
                let flows=flows.clone();
                let state=state.clone();
                let routes=routes.clone();
                sessions.spawn(async move {
                    let _slot=slot;
                    // A failed handshake or channel affects only this peer.
                    connection(socket,peer,server,users,flows,state,routes).await
                });
            }
        }
    }
}

struct Mapping {
    lease: Arc<Lease>,
    binding: SshBinding,
    _guard: admin::Guard,
}

impl futures::Stream for Mapping {
    type Item = std::io::Result<SshRequest>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.binding).poll_next(cx)
    }
}

type Listeners = StreamMap<u16, Mapping>;

struct Owner {
    routes: SshRoutes,
    state: admin::State,
    run: String,
    client: Arc<str>,
    _session: admin::Guard,
}

impl Owner {
    async fn bind(
        &self,
        listeners: &mut Listeners,
        table: &mut ForwardTable,
        request: ForwardRequest,
    ) -> Option<u16> {
        let Endpoint::Tcp { host, port } = request.endpoint() else {
            return None;
        };
        let requested = *port;
        if host.len() > 64 || (requested != 0 && listeners.contains_key(port)) {
            return None;
        }
        let mut binding = self.routes.bind(&self.client, host, requested).await.ok()?;
        let selector = if requested == 0 {
            binding.port()?
        } else {
            requested
        };
        // Approve only after reserving the socket or named route. A denied
        // request drops the reservation without publishing a mapping.
        let lease = Arc::new(table.approve(request, selector, ()).ok()?);
        let guard = self
            .state
            .ssh_mapping(&self.run, &self.client, &binding, selector);
        binding.publish();
        listeners.insert(
            selector,
            Mapping {
                lease,
                binding,
                _guard: guard,
            },
        );
        Some(selector)
    }

    async fn serve(&self, mut conn: Connection, flows: Arc<Semaphore>) -> Result<()> {
        let mut table = ForwardTable::new(&conn)?;
        let mut listeners = Listeners::new();
        let mut active = FuturesUnordered::new();
        loop {
            tokio::select! {
                input = conn.incoming() => match input {
                    None => return Ok(()),
                    Some(Incoming::Channel(open)) => open.reject()?,
                    Some(Incoming::Global(global)) => {
                        // Dropping an unsupported request sends a negative reply.
                        let Ok(request) = ForwardRequest::parse(global) else { continue };
                        let Some(port) = request.endpoint().port() else { continue };
                        if request.is_cancel() {
                            if table.cancel(request).is_ok() {
                                listeners.remove(&port);
                            }
                        } else if self.bind(&mut listeners, &mut table, request).await.is_none() {
                            self.state.native_log().warn("ssh_forward_rejected", Fields {
                                port: Some(port), client_id: Some(&self.client), code: Some("policy_or_bind"),
                                ..Fields::session(&self.run)
                            });
                        }
                    }
                },
                Some((port,accepted))=listeners.next(), if !listeners.is_empty()=>{
                    let request=match accepted {
                        Ok(request)=>request,
                        Err(err) if err.kind()==std::io::ErrorKind::ConnectionAborted=>continue,
                        Err(err)=>return Err(err.into()),
                    };
                    if active.len()>=MAX_FLOWS {continue;}
                    let Ok(slot)=flows.clone().try_acquire_owned() else {continue};
                    let Some((_,mapping))=listeners.iter().find(|(p,_)|*p==port) else {continue};
                    let progress=Arc::new(RelayProgress::default());
                    let guard=(!request.probe() && !request.refused()).then(||
                        self.state.ssh_flow(&self.run,&self.client,&mapping.binding,&request,progress.clone()));
                    let lease = mapping.lease.clone();
                    active.push(async move {
                        let (_slot,_guard)=(slot,guard);
                        // Keep private visitor addresses in gateway diagnostics only.
                        let peer=if request.visitor().is_some() || request.probe() {
                            SocketAddr::from(([127,0,0,1],0))
                        } else { request.peer() };
                        let open = async move { Ok(timeout(DEADLINE, lease.open(peer)).await??) };
                        request.relay(open,&progress).await
                    });
                }
                Some(result)=active.next(), if !active.is_empty()=>{
                    if result.is_err() {
                        self.state.native_log().event(rfrp_native::diagnostics::Level::Debug,"ssh_flow_ended",Fields::session(&self.run));
                    }
                }
            }
        }
    }
}

async fn connection(
    socket: TcpStream,
    peer: SocketAddr,
    server: Server,
    users: Users,
    flows: Arc<Semaphore>,
    state: admin::State,
    routes: SshRoutes,
) -> Result<()> {
    socket.set_nodelay(true)?;
    let conn = server.accept(socket).await?;
    let login = conn.principal().context("missing SSH login")?;
    let fingerprint = login
        .fingerprint
        .as_deref()
        .context("SSH public key required")?;
    let algorithm = users.get(&login.username).context("unknown SSH user")?;

    let run = format!("{:032x}", rand::random::<u128>());
    let client: Arc<str> = format!("ssh:{}", login.username).into();
    let session = state.ssh_session(
        &run,
        &client,
        &json!({"user":login.username}),
        peer,
        Some(keys::client_identity(algorithm, fingerprint)),
    );
    let owner = Owner {
        routes,
        state,
        run,
        client,
        _session: session,
    };
    owner.serve(conn, flows).await
}

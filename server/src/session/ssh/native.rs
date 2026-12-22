//! OpenSSH -N -R. No shell or exec session is required or accepted.
//! The SSH driver supervises one forwarding task per authenticated session.
use super::{keys, transport};
use crate::admin;
use anyhow::{ensure, Context, Result};
use futures::{stream::FuturesUnordered, StreamExt};
use rfrp_native::{
    codec::RelayProgress,
    config::ServerConfig,
    diagnostics::Fields,
    session::{SshBinding, SshRequest, SshRoutes},
};
use russh::{
    keys::{HashAlg, PublicKey},
    server::{self, Auth, Handle, Session},
    MethodKind, MethodSet,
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
    sync::{mpsc, oneshot, Semaphore},
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};
use tokio_stream::StreamMap;

const MAX_CONNECTIONS: usize = 64;
const MAX_CHANNELS: usize = 128;
const DEADLINE: Duration = Duration::from_secs(10);

type Users = Arc<HashMap<String, PublicKey>>;

pub(crate) struct Gateway {
    config_file: PathBuf,
    listen: SocketAddr,
    server: Arc<server::Config>,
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
        let mut fingerprints = HashSet::from([host.public_key().fingerprint(HashAlg::Sha256)]);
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
                fingerprints.insert(key.fingerprint(HashAlg::Sha256)),
                "{} duplicates a user or host key. Assign a separate key to each SSH identity",
                key_field()
            );
            users.insert(grant.name.clone(), key);
        }
        let mut methods = MethodSet::empty();
        methods.push(MethodKind::PublicKey);
        Ok(Some(Self {
            config_file: path.to_owned(),
            listen: settings.listen,
            server: transport(host, methods),
            users: Arc::new(users),
        }))
    }

    pub(crate) fn describe(&self, info: &mut Value) {
        info["ssh"] = json!({"listen":self.listen,"users":self.users.len(),"auth":"publickey"});
        info["sshHostKey"] = keys::public_identity(self.server.keys[0].public_key());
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
    let flows = Arc::new(Semaphore::new(1024));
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

struct Login {
    name: String,
    key: Value,
}

enum Request {
    Bind {
        host: String,
        port: u16,
        response: oneshot::Sender<Option<u16>>,
    },
    Cancel {
        host: String,
        port: u16,
        response: oneshot::Sender<bool>,
    },
}

struct Handler {
    users: Users,
    verified: Option<Login>,
    login: Option<oneshot::Sender<Login>>,
    requests: mpsc::Sender<Request>,
}

impl Handler {
    fn authorized(&self, name: &str, key: &PublicKey, algorithm: &str) -> bool {
        !matches!(algorithm, "ssh-rsa" | "ssh-dss")
            && self
                .users
                .get(name)
                .is_some_and(|user| user.key_data() == key.key_data())
    }
}

impl server::Handler for Handler {
    type Error = anyhow::Error;

    async fn auth_publickey_offered(
        &mut self,
        name: &str,
        offer: server::PublicKeyOffer<'_>,
    ) -> Result<Auth> {
        Ok(
            if self.authorized(name, offer.public_key, offer.algorithm.as_str()) {
                Auth::Accept
            } else {
                Auth::reject()
            },
        )
    }

    async fn auth_publickey(
        &mut self,
        name: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth> {
        if !self.authorized(name, key.public_key, key.algorithm.as_str()) {
            return Ok(Auth::reject());
        }
        let mut identity = keys::public_identity(key.public_key);
        identity["signature"] = key.algorithm.as_str().into();
        self.verified = Some(Login {
            name: name.into(),
            key: identity,
        });
        Ok(Auth::Accept)
    }

    async fn auth_succeeded(&mut self, _: &mut Session) -> Result<()> {
        let login = self.verified.take().context("SSH public key required")?;
        self.login
            .take()
            .context("duplicate SSH login")?
            .send(login)
            .map_err(|_| anyhow::anyhow!("SSH login expired"))
    }

    async fn tcpip_forward(&mut self, host: &str, port: &mut u32, _: &mut Session) -> Result<bool> {
        let Ok(requested) = u16::try_from(*port) else {
            return Ok(false);
        };
        if host.len() > 64 {
            return Ok(false);
        }
        let (response, accepted) = oneshot::channel();
        self.requests
            .send(Request::Bind {
                host: host.into(),
                port: requested,
                response,
            })
            .await?;
        let Some(bound) = accepted.await? else {
            return Ok(false);
        };
        *port = u32::from(bound);
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        host: &str,
        port: u32,
        _: &mut Session,
    ) -> Result<bool> {
        let Ok(port) = u16::try_from(port) else {
            return Ok(false);
        };
        if host.len() > 64 {
            return Ok(false);
        }
        let (response, accepted) = oneshot::channel();
        self.requests
            .send(Request::Cancel {
                host: host.into(),
                port,
                response,
            })
            .await?;
        Ok(accepted.await?)
    }
}

struct Mapping {
    host: String,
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
    async fn bind(&self, listeners: &mut Listeners, host: String, requested: u16) -> Option<u16> {
        if requested != 0 && listeners.contains_key(&requested) {
            return None;
        }
        let mut binding = self
            .routes
            .bind(&self.client, &host, requested)
            .await
            .ok()?;
        let selector = if requested == 0 {
            binding.port()?
        } else {
            requested
        };
        let guard = self
            .state
            .ssh_mapping(&self.run, &self.client, &binding, selector);
        binding.publish();
        listeners.insert(
            selector,
            Mapping {
                host,
                binding,
                _guard: guard,
            },
        );
        Some(selector)
    }

    async fn serve(
        &self,
        handle: Handle,

        mut requests: mpsc::Receiver<Request>,
        flows: Arc<Semaphore>,
    ) -> Result<()> {
        let mut listeners = Listeners::new();
        let mut active = FuturesUnordered::new();
        loop {
            tokio::select! {
                request=requests.recv()=>match request {
                    None=>return Ok(()),
                    Some(Request::Bind{host,port,response})=>{
                        let assigned=self.bind(&mut listeners,host,port).await;
                        if assigned.is_none() {
                            self.state.native_log().warn("ssh_forward_rejected",Fields{
                                port:Some(port),client_id:Some(&self.client),code:Some("policy_or_bind"),
                                ..Fields::session(&self.run)
                            });
                        }
                        let _=response.send(assigned);
                    }
                    Some(Request::Cancel{host,port,response})=>{
                        let matched=listeners.iter().any(|(p,b)|*p==port && b.host==host);
                        if matched { listeners.remove(&port); }
                        let _=response.send(matched);
                    }
                },
                Some((port,accepted))=listeners.next(), if !listeners.is_empty()=>{
                    let request=match accepted {
                        Ok(request)=>request,
                        Err(err) if err.kind()==std::io::ErrorKind::ConnectionAborted=>continue,
                        Err(err)=>return Err(err.into()),
                    };
                    if active.len()>=MAX_CHANNELS {continue;}
                    let Ok(slot)=flows.clone().try_acquire_owned() else {continue};
                    let Some((_,mapping))=listeners.iter().find(|(p,_)|*p==port) else {continue};
                    let progress=Arc::new(RelayProgress::default());
                    let guard=(!request.probe() && !request.refused()).then(||
                        self.state.ssh_flow(&self.run,&self.client,&mapping.binding,&request,progress.clone()));
                    let host=mapping.host.clone();
                    let handle=handle.clone();
                    active.push(async move {
                        let (_slot,_guard)=(slot,guard);
                        // Keep private visitor addresses in gateway diagnostics only.
                        let peer=if request.visitor().is_some() || request.probe() {
                            SocketAddr::from(([127,0,0,1],0))
                        } else { request.peer() };
                        let open=async move {
                            let channel=timeout(DEADLINE,handle.channel_open_forwarded_tcpip(
                                host,u32::from(port),peer.ip().to_string(),u32::from(peer.port()))).await??;
                            Ok(channel.into_stream())
                        };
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
    server: Arc<server::Config>,
    users: Users,
    flows: Arc<Semaphore>,
    state: admin::State,
    routes: SshRoutes,
) -> Result<()> {
    socket.set_nodelay(true)?;
    let (login, authenticated) = oneshot::channel();
    let (tx, requests) = mpsc::channel(1);
    let handler = Handler {
        users: users.clone(),
        verified: None,
        login: Some(login),
        requests: tx,
    };
    let deadline = Instant::now() + DEADLINE;
    let (handle, driver) =
        timeout_at(deadline, server::start_stream(server, socket, handler)).await??;
    tokio::pin!(driver);
    let login = tokio::select! {
        result=&mut driver=>return result,
        login=timeout_at(deadline,authenticated)=>login??,
    };

    let run = format!("{:032x}", rand::random::<u128>());
    let client: Arc<str> = format!("ssh:{}", login.name).into();
    let session = state.ssh_session(
        &run,
        &client,
        &json!({"user":login.name}),
        peer,
        Some(login.key),
    );
    let owner = Owner {
        routes,
        state,
        run,
        client,
        _session: session,
    };
    // Keep polling the protocol while one busy forwarding loop handles all
    // channels. Dropping the parent must also cancel its listeners and flows.
    let mut forwarding = JoinSet::new();
    forwarding.spawn(async move { owner.serve(handle, requests, flows).await });
    tokio::select! {
        result = &mut driver => {
            forwarding.abort_all();
            let child = forwarding.join_next().await;
            result?;
            match child {
                Some(Err(err)) if err.is_cancelled() => Ok(()),
                Some(done) => done?,
                None => Ok(()),
            }
        }
        done = forwarding.join_next() => done.expect("one forwarding task")?,
    }
}

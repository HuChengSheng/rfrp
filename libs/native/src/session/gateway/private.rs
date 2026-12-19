//! A private service occupies an in-memory registration only. A request owns
//! the authenticated access socket until a provider work connection is ready.
use super::*;
use crate::private::{Path, Rule, Target};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Weak;

mod policy;
pub(super) use policy::{Plan, Rules};

pub(super) struct Directory {
    discovery: Option<direct::Broker>,
    state: Mutex<State>,
}

struct State {
    revision: u64,
    rules: Arc<Rules>,
    // Registrations outlive policy changes. No traffic is admitted without
    // a matching rule, even when the provider is still connected.
    slots: HashMap<Target, Weak<Mutex<Provider>>>,
    // Allocate a cancellation signal only for pairs that actually have work.
    active: HashMap<Target, HashMap<String, Permission>>,
}

// Queued tickets hold only weak senders. A removed authorization can never
// revive when the same name is added again. Active transfers acknowledge
// cancellation by dropping their receivers.
struct Permission {
    access: Arc<watch::Sender<bool>>,
    direct: Option<Arc<watch::Sender<bool>>>,
}

impl Default for Permission {
    fn default() -> Self {
        Self {
            access: Arc::new(watch::channel(false).0),
            direct: None,
        }
    }
}

fn activate(signal: &Weak<watch::Sender<bool>>) -> Result<watch::Receiver<bool>> {
    let current = signal
        .upgrade()
        .context("private authorization withdrawn")?
        .subscribe();
    ensure!(!*current.borrow(), "private authorization withdrawn");
    Ok(current)
}

type Slot = Arc<Mutex<Provider>>;

#[derive(Default)]
struct Provider {
    reserved: bool,
    active: Option<(mpsc::Sender<Queued>, bool)>,
}

pub(super) struct Subscription {
    direct: bool,
    pub kind: ServiceKind,
    incoming: mpsc::Receiver<Queued>,
    slot: Slot,
    sender: mpsc::Sender<Queued>,
}

impl Subscription {
    pub fn publish(&mut self) {
        self.slot.lock().unwrap().active = Some((self.sender.clone(), self.direct));
    }

    // Queued requests hold no cleanup acknowledgements. Subscribe once when
    // the provider takes the request, before assigning any work connection.
    pub fn poll_request(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Request>> {
        loop {
            let Some(queued) = std::task::ready!(self.incoming.poll_recv(cx)) else {
                return std::task::Poll::Ready(None);
            };
            if let Ok(request) = queued.admit() {
                return std::task::Poll::Ready(Some(request));
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        *self.slot.lock().unwrap() = Provider::default();
    }
}

struct Queued {
    permission: Weak<watch::Sender<bool>>,
    direct_permission: Option<Weak<watch::Sender<bool>>>,
    lease: grants::AccessLease,
    expiry: expiry::Expiry,
    data: AccessData,
}

impl Queued {
    fn admit(self) -> Result<Request> {
        self.expiry.check()?;
        let authorization = Authorization {
            active: activate(&self.permission)?,
            retire: self.lease.activate()?,
            lease: self.lease,
            expiry: self.expiry,
        };
        Ok(Request {
            data: self.data,
            authorization,
            direct_permission: self.direct_permission.as_ref().map(activate).transpose()?,
        })
    }
}

struct AccessData {
    try_lan: bool,
    discovery: Option<direct::Broker>,
    path: Path,
    peer: SocketAddr,
    kind: ServiceKind,
    compression: Compression,
    wire: Wire,
}

impl AccessData {
    // The visitor waits for the gateway's decision before sending any more
    // bytes. EOF, a reset or unsolicited data all invalidate the assignment.
    // Stop reading here as soon as negotiation or application traffic starts.
    async fn abandoned(&mut self) {
        let _ = self.wire.read(&mut [0]).await;
    }
}

pub(super) struct Request {
    data: AccessData,
    authorization: Authorization,
    direct_permission: Option<watch::Receiver<bool>>,
}

struct Authorization {
    active: watch::Receiver<bool>,
    retire: watch::Receiver<bool>,
    lease: grants::AccessLease,
    expiry: expiry::Expiry,
}

impl Authorization {
    async fn cancelled(&mut self) {
        tokio::select! {
            _ = self.active.changed() => {}
            _ = self.retire.changed() => {}
            _ = self.lease.disconnected() => {}
            _ = self.expiry.elapsed() => {}
        }
    }

    async fn run<T>(mut self, work: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.cancelled() => bail!("private authorization or access session ended"),
            result = work => result,
        }
    }
}

impl Request {
    pub fn visitor(&self) -> &str {
        self.authorization.lease.instance()
    }
    pub fn compression(&self) -> Compression {
        self.data.compression
    }
    pub fn peer(&self) -> SocketAddr {
        self.data.peer
    }
    pub fn kind(&self) -> ServiceKind {
        self.data.kind
    }

    pub async fn assignment_cancelled(&mut self) {
        tokio::select! {
            _ = self.authorization.cancelled() => {}
            _ = self.data.abandoned() => {}
            _ = async {
                if let Some(signal) = &mut self.direct_permission {
                    let _ = signal.changed().await;
                }
            }, if self.direct_permission.is_some() => {}
        }
    }

    pub fn select_lan(&mut self, provider_ip: std::net::IpAddr) {
        // Only gateway-observed source addresses can trigger a LAN exchange.
        let a = provider_ip.to_canonical();
        let b = self.data.peer.ip().to_canonical();
        self.data.try_lan = a == b
            || matches!((a,b),
            (std::net::IpAddr::V6(x),std::net::IpAddr::V6(y))
                if x.octets()[..8] == y.octets()[..8]);
    }

    pub fn requires_unavailable_path(&self) -> bool {
        self.data.path == Path::Direct && self.data.discovery.is_none()
    }

    pub async fn refuse(mut self) -> Result<()> {
        self.authorization
            .run(send(
                &mut self.data.wire,
                &Message::DirectFallback {
                    reason: direct::Failure::Disabled,
                    relay: false,
                },
            ))
            .await
    }

    pub fn allowed(&self) -> bool {
        let auth = &self.authorization;
        !auth.active.has_changed().unwrap_or(true)
            && !auth.retire.has_changed().unwrap_or(true)
            && !self
                .direct_permission
                .as_ref()
                .is_some_and(|s| s.has_changed().unwrap_or(true))
            && !auth.lease.closed()
            && auth.expiry.check().is_ok()
    }

    pub async fn ssh<S>(
        mut self,
        open: impl std::future::Future<Output = Result<S>>,
        progress: &codec::RelayProgress,
    ) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        ensure!(
            self.data.kind == ServiceKind::Ptcp && self.allowed(),
            "invalid or expired SSH private request"
        );
        if self.requires_unavailable_path() {
            return self.refuse().await;
        }
        self.authorization.run(async {
            let provider = tokio::select! {
                biased;
                _ = self.data.abandoned() => bail!("private visitor disconnected before SSH channel opened"),
                result = open => result?,
            };
            let ready = if self.data.path.relay() {
                Message::AccessReady {}
            } else {
                Message::DirectFallback {
                    reason: direct::Failure::SshRelayOnly,
                    relay: true,
                }
            };
            send(&mut self.data.wire, &ready).await?;
            progress.set_private_direct(false);
            codec::raw_provider(provider, self.data.wire, self.data.compression, progress).await
        })
        .await
    }

    pub async fn relay(
        mut self,
        mut provider: Wire,
        provider_mode: Compression,
        progress: &codec::RelayProgress,
    ) -> Result<RelayStats> {
        ensure!(self.allowed(), "private access expired or withdrawn");
        let visitor_mode = self.data.compression;
        self.authorization.run(async {
            if !self.data.path.relay() {
                let mut direct_permission = self.direct_permission;
                let negotiate = async {
                    let direct = direct::coordinate(
                        self.data.discovery.as_ref(), &mut provider, &mut self.data.wire,
                        self.data.path, visitor_mode, self.data.try_lan,
                    ).await?;
                    progress.set_private_direct(direct);
                    if direct {
                        direct::hold(&mut provider, &mut self.data.wire).await?;
                    }
                    Ok::<_,anyhow::Error>(direct)
                };
                let direct = tokio::select! {
                    biased;
                    _ = async { if let Some(signal) = &mut direct_permission { let _ = signal.changed().await; } },
                        if direct_permission.is_some() =>
                        bail!("private direct permission withdrawn"),
                    result = negotiate => result?,
                };
                if direct { return Ok(RelayStats::default()); }
            } else {
                send(&mut provider, &Message::Begin {}).await?;
                send(&mut self.data.wire, &Message::AccessReady {}).await?;
                progress.set_private_direct(false);
            }
            // A failed direct attempt retains both original relay policies.
            codec::forward_frames(
                self.data.wire,
                provider,
                visitor_mode,
                provider_mode,
                self.data.kind == ServiceKind::Pudp,
                progress,
            )
            .await
        })
        .await
    }
}

impl Directory {
    pub fn new(rules: &[Rule], discovery: Option<&direct::Broker>) -> Self {
        Self {
            discovery: discovery.cloned(),
            state: Mutex::new(State {
                revision: 1,
                rules: Arc::new(Rules::new(rules)),
                slots: HashMap::new(),
                active: HashMap::new(),
            }),
        }
    }

    pub fn subscribe(
        &self,
        provider: &str,
        service: &str,
        kind: ServiceKind,
        direct: bool,
    ) -> Result<Subscription> {
        use crate::private::Protocol;
        let protocol = match kind {
            ServiceKind::Ptcp => Protocol::Tcp,
            ServiceKind::Pudp => Protocol::Udp,
            ServiceKind::Vnet => Protocol::Vnet,
            _ => bail!("invalid private service type"),
        };
        let target = Target {
            provider: provider.into(),
            service: service.into(),
            protocol,
        };
        let mut state = self.state.lock().unwrap();
        ensure!(state.rules.contains(&target), "private service not granted");
        let slot = state
            .slots
            .get(&target)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let slot = Slot::default();
                state.slots.insert(target, Arc::downgrade(&slot));
                slot
            });
        let mut provider = slot.lock().unwrap();
        ensure!(!provider.reserved, "private service already registered");
        provider.reserved = true;
        let (sender, incoming) = mpsc::channel(16);
        Ok(Subscription {
            direct,
            kind,
            slot: slot.clone(),
            incoming,
            sender,
        })
    }

    pub fn denied(&self, visitor: &str, targets: &[Target]) -> Result<Option<usize>> {
        ensure!(targets.len() <= MAX_SERVICES, "too many private listeners");
        let state = self.state.lock().unwrap();
        Ok(targets
            .iter()
            .position(|target| state.rules.authorized(target, visitor).is_none()))
    }

    #[expect(clippy::too_many_arguments, reason = "dispatch binds the tunnel to its access lease and path policy in one operation")]
    pub fn dispatch(
        &self,
        target: Target,
        peer: SocketAddr,
        wire: Wire,
        lease: grants::AccessLease,
        compression: Compression,
        expiry: expiry::Expiry,
        path: Path,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let direct = state
            .rules
            .authorized(&target, &lease.owner)
            .context("private access not granted")?;
        ensure!(
            path.relay() || target.protocol.kind().supports_direct(),
            "direct requires ptcp or vnet"
        );
        let slot = state
            .slots
            .get(&target)
            .and_then(Weak::upgrade)
            .context("private provider unavailable")?;
        let (tx, provider_direct) = slot
            .lock()
            .unwrap()
            .active
            .clone()
            .context("private provider unavailable")?;
        let permission = state
            .active
            .entry(target.clone())
            .or_default()
            .entry(lease.owner.clone())
            .or_default();
        let may_probe = !path.relay() && provider_direct && direct;
        let request = Queued {
            permission: Arc::downgrade(&permission.access),
            direct_permission: may_probe.then(|| {
                Arc::downgrade(
                    permission
                        .direct
                        .get_or_insert_with(|| Arc::new(watch::channel(false).0)),
                )
            }),
            data: AccessData {
                try_lan: false,
                discovery: self.discovery.clone().filter(|_| provider_direct && direct),
                path,
                peer,
                kind: target.protocol.kind(),
                wire,
                compression,
            },
            lease,
            expiry,
        };
        tx.try_send(request)
            .map_err(|_| anyhow::anyhow!("private provider busy"))
    }
}

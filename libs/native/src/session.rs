//! Native sessions authenticate control and work channels before decoding
//! any application frames. Gateway and agent select the transport locally.
mod agent;
mod backend;
pub use backend::{BackendMapping, BackendObservation};
use backend::Outcome;
mod channel;
pub(crate) mod work_auth;
#[cfg(test)]
mod control_transport_tests;
mod direct;
mod mux;
pub(crate) mod quic;
mod gateway;

use std::net::SocketAddr;
use portable_atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

use crate::codec::{Compression, RelayStats};
use crate::config::ServiceKind;
pub use agent::{connect, connect_managed, connect_with_ready, connect_observed, AgentStatus, Ready, TargetReloader};
pub(crate) use agent::validate_initial_login;
pub use gateway::{serve, GatewayCertificate, GrantReloader, PreparedServer, NativeListener, SshRoutes, SshBinding, SshRequest};
pub use crate::ingress::RouteStatus;
pub use crate::ingress::SiteCertificates;

const DEADLINE: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const HEARTBEAT: Duration = Duration::from_secs(15);
const INACTIVITY: Duration = Duration::from_secs(50);
const VERSION: u8 = 1;
const WORK_FORMAT: u8 = 1;
const MAX_MESSAGE: usize = 64 * 1024;
pub(crate) const MAX_SERVICES: usize = 64;
pub(crate) const MAX_FLOWS: usize = 128;

/// One control task updates these per-run counters. The admin plane samples
/// them without acquiring the gateway registry from the data path.
#[derive(Default)]
pub struct PoolStats {
    protocol: crate::config::Protocol,
    quic: Option<std::sync::Arc<quic::Counters>>,
    tls: bool,
    multiplexed: bool,
    default_mux: bool,
    work_modes: AtomicUsize,
    policy: std::sync::Mutex<PoolPolicy>,
    idle: AtomicUsize,
    target: AtomicUsize,
    work_authorized: AtomicU64,
    stream_starts: AtomicU64,
    prewarmed: AtomicU64,
    demand: AtomicU64,
    fulfilled: AtomicU64,
    timed_out: AtomicU64,
    cancelled: AtomicU64,
    backend_failed: AtomicU64,
    registered: AtomicUsize,
    draining: std::sync::atomic::AtomicBool,
    control: std::sync::Mutex<ControlSample>,
}

#[derive(Default, Clone, Copy)]
struct ControlSample {
    sent: u64,
    pongs: u64,
    last_pong: Option<tokio::time::Instant>,
    last_control: Option<tokio::time::Instant>,
    reading_since: Option<tokio::time::Instant>,
}

#[derive(Default, Clone, Copy, Serialize)]
struct PoolPolicy {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    automatic: bool,
    // A legacy peer never sends a Standby when its pool is disabled.
    // Absence of that message is not an explicit request for zero.
    requested: Option<usize>,
    limit: usize,
    dynamic: bool,
    revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_revision: Option<u64>,
    pending: bool,
}

impl PoolStats {
    pub const SESSION_LIMIT: usize = 64;
    pub const SERVICE_LIMIT: usize = MAX_SERVICES;

    /// Number of registered services, including mappings with suspended ports.
    pub fn registered_services(&self) -> usize {
        self.registered.load(Ordering::Relaxed)
    }

    /// Pending, allocated, expired, cancelled and backend failures. Only
    /// on-demand work is counted. A warm hit does not enter this queue.
    pub fn work_waits(&self) -> [u64; 5] {
        let served = self.fulfilled.load(Ordering::Relaxed);
        let expired = self.timed_out.load(Ordering::Relaxed);
        let cancelled = self.cancelled.load(Ordering::Relaxed);
        let failed = self.backend_failed.load(Ordering::Relaxed);
        let pending = self.demand.load(Ordering::Relaxed)
            .saturating_sub(served + expired + cancelled + failed);
        [pending, served, expired, cancelled, failed]
    }

    /// The gateway probes the control connection. Any complete control
    /// message finishes a read. Pool keepalives use independent streams.
    pub fn heartbeat(&self) -> serde_json::Value {
        let state = *self.control.lock().unwrap();
        let now = tokio::time::Instant::now();
        let age = |at| now.saturating_duration_since(at).as_millis() as u64;
        serde_json::json!({
            "interval_seconds": HEARTBEAT.as_secs(),
            "timeout_seconds": INACTIVITY.as_secs(),
            "sent": state.sent,
            "pongs": state.pongs,
            "last_pong_ms_ago": state.last_pong.map(age),
            "last_control_ms_ago": state.last_control.map(age),
            "remaining_ms": state.reading_since.map(|at| (INACTIVITY.as_millis() as u64).saturating_sub(age(at))),
        })
    }

    pub fn protocol(&self) -> &'static str { self.protocol.name() }
    pub fn transport_tls(&self) -> bool { self.tls }
    pub fn multiplexed(&self) -> bool { self.multiplexed }

    fn set_modes(&self, offers: &[Offer]) {
        let modes = offers.iter().fold(0, |bits, s| bits | if s.work_policy().mode.multiplexed() { 2 } else { 1 });
        self.work_modes.store(modes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let (policy, idle) = {
            let policy = self.policy.lock().unwrap();
            (*policy, self.idle.load(Ordering::Acquire))
        };
        let [pending, served, expired, cancelled, failed] = self.work_waits();
        let mut snapshot = serde_json::json!({
            "default_multiplex": self.default_mux,
            "work_mode": match self.work_modes.load(Ordering::Relaxed) {
                1 => "independent", 2 => "multiplexed", 3 => "mixed", _ => "none",
            },
            "pool_policy": policy,
            "pool_count": self.target.load(Ordering::Acquire),
            "pool_mode": if policy.automatic { "auto" } else { "fixed" },
            "authorized_work_connections": self.work_authorized.load(Ordering::Relaxed),
            "stream_starts": self.stream_starts.load(Ordering::Relaxed),
            "idle_work_connections": idle,
            "prewarmed_connections": self.prewarmed.load(Ordering::Relaxed),
            "on_demand_connections": pending + served + expired + cancelled + failed,
            "pending_work_requests": pending,
            "fulfilled_work_requests": served,
            "timed_out_work_requests": expired,
            "cancelled_work_requests": cancelled,
            "backend_failed_work_requests": failed,
        });
        if let Some(stats) = &self.quic { snapshot["quic_datagrams"] = stats.snapshot(); }
        if self.draining.load(Ordering::Relaxed) {
            snapshot["draining"] = true.into();
            snapshot["pool_count"] = 0.into();
        }
        snapshot
    }
}

pub fn verify_client(config: &crate::config::ClientConfig) -> Result<()> {
    if let channel::AgentChannel::Accounts(client) = channel::AgentChannel::new(config, channel::AgentChannel::roots(config)?)? {
        if let Some(source) = client.oidc { source.check_file()?; }
    }
    Ok(())
}

pub fn verify_server(config: &crate::config::ServerConfig) -> Result<()> {
    if config.auth.as_ref().is_some_and(|a| a.uses_helper()) {
        crate::tls::auth::verify_material(config)?;
    } else {
        channel::GatewayChannel::new(config)?;
    }
    crate::ingress::Hub::new(&config.routes)?;
    Ok(())
}

/// The owner of each guard is the corresponding live transport resource.
/// Dropping a guard retires the matching management record.
#[expect(clippy::too_many_arguments, reason = "observer callbacks extend the public event API through default methods")]
pub trait Events: Send + Sync {
    fn session(&self, run: &str, agent: &str) -> Box<dyn Send>;
    fn session_with_pool(
        &self,
        run: &str,
        agent: &str,
        _pool: std::sync::Arc<PoolStats>,
    ) -> Box<dyn Send> {
        self.session(run, agent)
    }
    /// Authenticated control connection only. Existing observers can ignore the certificate.
    fn session_with_certificate(
        &self,
        run: &str,
        agent: &str,
        pool: std::sync::Arc<PoolStats>,
        _certificate: Option<crate::tls::Certificate>,
    ) -> Box<dyn Send> {
        self.session_with_pool(run, agent, pool)
    }
    /// The authenticated tunnel account and the client instance are independent.
    fn session_with_account(
        &self,
        run: &str,
        client_id: &str,
        pool: std::sync::Arc<PoolStats>,
        cert: Option<crate::tls::Certificate>,
        _user: Option<&str>,
        _method: &str,
        _allow_ports: &[String],
    ) -> Box<dyn Send> {
        self.session_with_certificate(run, client_id, pool, cert)
    }
    fn session_ports_changed(&self, _run: &str, _allow_ports: &[String]) {}
    fn proxy(&self, run: &str, name: &str, port: u16, compressed: bool) -> Box<dyn Send>;
    fn private_proxy(&self, run: &str, name: &str, kind: ServiceKind, compressed: bool) -> Box<dyn Send> {
        let _ = kind;
        self.proxy(run, name, 0, compressed)
    }
    fn private_connection_policy(&self, run: &str, name: &str, kind: ServiceKind, visitor: &str,
        peer: SocketAddr, provider: Compression, _access: Compression,
        progress: std::sync::Arc<crate::codec::RelayProgress>, flow: Option<&str>) -> Box<dyn Send> {
        self.private_connection(run, name, kind, visitor, peer, provider.enabled(), progress, flow)
    }
    fn private_connection(&self, run: &str, name: &str, kind: ServiceKind, visitor: &str,
        peer: SocketAddr, compressed: bool, progress: std::sync::Arc<crate::codec::RelayProgress>, flow: Option<&str>) -> Box<dyn Send> {
        let _ = (kind,visitor,flow);
        self.connection_with_progress(run,name,peer,compressed,progress)
    }
    fn web_proxy(&self, run: &str, name: &str, port: u16, compressed: bool,
                 _kind:ServiceKind, _hosts:&[String], _status:RouteStatus,
                 _backend: Option<std::sync::Arc<BackendMapping>>) -> Box<dyn Send> {
        self.proxy(run, name, port, compressed)
    }
    fn web_connection(&self, run:&str, name:&str, peer:SocketAddr, compressed:bool,
                      progress:std::sync::Arc<crate::codec::RelayProgress>, _kind:ServiceKind, _flow:Option<&str>) -> Box<dyn Send> {
        self.connection_with_progress(run, name, peer, compressed, progress)
    }
    fn udp_proxy(&self, run: &str, name: &str, port: u16, compressed: bool,
                 _stats: std::sync::Arc<crate::codec::DatagramStats>,
                 _backend: Option<std::sync::Arc<BackendMapping>>) -> Box<dyn Send> {
        self.proxy(run, name, port, compressed)
    }
    fn udp_source(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                  progress: std::sync::Arc<crate::codec::RelayProgress>, _flow: Option<&str>,
                  _backend: Option<BackendObservation>) -> Box<dyn Send> {
        self.connection_with_progress(run, name, peer, compressed, progress)
    }
    /// New admissions use the new policy. Existing connection guards retain
    /// their original codec and mapping identity.
    fn proxy_multiplex(&self, _run: &str, _name: &str, _multiplexed: bool) {}
    fn proxy_compression_changed(&self, _run: &str, _name: &str, _compressed: bool) {}
    fn proxy_compression_policy(&self, run: &str, name: &str, policy: Compression) {
        self.proxy_compression_changed(run, name, policy.enabled());
    }
    fn proxy_with_backend(&self, run: &str, name: &str, port: u16, compressed: bool,
                          _backend: std::sync::Arc<BackendMapping>) -> Box<dyn Send> {
        self.proxy(run, name, port, compressed)
    }
    fn connection(
        &self,
        run: &str,
        name: &str,
        peer: SocketAddr,
        compressed: bool,
    ) -> Box<dyn Send>;
    fn connection_with_progress(
        &self,
        run: &str,
        name: &str,
        peer: SocketAddr,
        compressed: bool,
        _progress: std::sync::Arc<crate::codec::RelayProgress>,
    ) -> Box<dyn Send> {
        self.connection(run, name, peer, compressed)
    }
    fn connection_with_backend(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                               progress: std::sync::Arc<crate::codec::RelayProgress>,
                               _backend: BackendObservation) -> Box<dyn Send> {
        self.connection_with_progress(run, name, peer, compressed, progress)
    }
    fn completed(&self, _stats: &RelayStats) {}
    /// Bytes committed by a stream that did not finish with two clean FINs.
    fn interrupted(&self, _stats: &RelayStats) {}
    fn connection_with_flow(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                            progress: std::sync::Arc<crate::codec::RelayProgress>,
                            backend: Option<BackendObservation>, _flow: &str) -> Box<dyn Send> {
        match backend {
            Some(obs) => self.connection_with_backend(run, name, peer, compressed, progress, obs),
            None => self.connection_with_progress(run, name, peer, compressed, progress),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkMode {
    Independent,
    Multiplexed,
}

fn mode_summary(mut modes: impl Iterator<Item = bool>) -> &'static str {
    match modes.next() {
        None => "none",
        Some(first) if modes.any(|mode| mode != first) => "mixed",
        Some(true) => "multiplexed",
        Some(false) => "independent",
    }
}

impl WorkMode {
    fn from_mux(mux: bool) -> Self {
        if mux { Self::Multiplexed } else { Self::Independent }
    }

    fn multiplexed(self) -> bool { self == Self::Multiplexed }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkPolicy {
    http_epoch: Option<u64>,
    mode: WorkMode,
    compression: Compression,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stream_start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    multiplex: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    direct: bool,
    name: String,
    port: u16,
    // Session state only. A client cannot supply a gateway assignment.
    #[serde(skip)]
    assigned: Option<u16>,
    #[serde(default, skip_serializing_if = "ServiceKind::is_tcp")]
    kind: ServiceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    https_input: Option<crate::config::HttpsInput>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    request_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compression: Option<Compression>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    report_backend: bool,
}

impl Offer {
    // The wire omits the snapshot default. All live offers have a resolved policy.
    fn for_wire(offers: &[Self], default: Compression, mux: bool) -> Vec<Self> {
        offers.iter().cloned().map(|mut offer| {
            offer.multiplex = offer.multiplex.filter(|&m| m != mux);
            offer.compression = offer.compression.filter(|&policy| policy != default);
            offer
        }).collect()
    }

    fn resolve(offers: &mut [Self], default: Compression, mux: bool) {
        for offer in offers {
            offer.multiplex.get_or_insert(mux);
            offer.compression.get_or_insert(default);
        }
    }

    fn work_policy(&self) -> WorkPolicy {
        WorkPolicy { http_epoch: self.http_epoch, mode: WorkMode::from_mux(self.multiplex.unwrap_or_default()), compression: self.policy() }
    }

    fn needs_mux(offers: &[Self], default: bool, access: bool) -> bool {
        (default && (access || offers.is_empty())) || offers.iter().any(|s| s.multiplex.unwrap_or(default))
    }

    fn standby_mode(offers: &[Self], default: bool) -> WorkMode {
        WorkMode::from_mux(if offers.is_empty() { default } else {
            offers.iter().all(|s| s.multiplex.unwrap_or(default))
        })
    }

    fn policy(&self) -> Compression {
        self.compression.unwrap_or_default()
    }

    fn automatic(&self) -> bool {
        self.kind.automatic(self.port)
    }

    fn effective_port(&self) -> u16 {
        self.assigned.unwrap_or(self.port)
    }

    // Only a codec change may share a live port. Neither a rename nor a
    // change in backend disclosure can inherit an existing registration.
    fn same_registration(&self, other: &Self) -> bool {
        self.port == other.port && self.assigned == other.assigned && self.kind == other.kind && self.https_input == other.https_input
            && self.request_source == other.request_source && self.direct == other.direct
            && self.name == other.name && self.report_backend == other.report_backend
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TcpStart {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    addresses: Option<(SocketAddr, SocketAddr)>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    Login {
        version: u8,
        work_format: u8,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_pool: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        multiplex: bool,
        #[serde(default, skip_serializing_if = "Compression::is_auto")]
        compression: Compression,
        services: Vec<Offer>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        access: Vec<crate::private::Target>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_ports: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_services: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_count: Option<usize>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_pool_limit: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_renew_device: bool,
    },
    DeviceRenewal {
        certificate: String,
    },
    Ready {
        version: u8,
        work_format: u8,
        pool_limit: usize,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        multiplex: bool,
        run: String,
        // In request order, only for public TCP/UDP requests with port 0.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assigned: Vec<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_ports: Option<Vec<u16>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        backend_reports: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_services: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_count: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_limit_revision: Option<u64>,
    },
    PoolTarget { epoch: u64, target: usize },
    Retire { epoch: u64, target: usize },
    PoolLimit {
        revision: u64,
        limit: usize,
    },
    PoolLimitAck {
        revision: u64,
    },
    Services {
        revision: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_pool: bool,
        #[serde(default, skip_serializing_if = "Compression::is_auto")]
        compression: Compression,
        services: Vec<Offer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_count: Option<usize>,
    },
    ServicesResult {
        revision: u64,
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        assigned: Vec<u16>,
        active_ports: Vec<u16>,
        backend_reports: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_count: Option<usize>,
    },
    ServicesAck {
        revision: u64,
    },
    Ports {
        revision: u64,
        active_ports: Vec<u16>,
    },
    PortsAck {
        revision: u64,
    },
    Denied {
        reason: String,
    },
    // Sent only on a disposable authenticated work stream. An older gateway
    // can close it without losing the session or any active registrations.
    CheckAccess { version: u8, run: String, targets: Vec<crate::private::Target> },
    AccessChecked { denied: Option<usize> },
    // Read-only query on a disposable, authenticated stream. Never sent
    // on the control stream, including when querying an older gateway.
    RouteHealth { version: u8, run: String },
    RouteHealthResult {
        routes_revision: u64,
        service_revision: u64,
        rows: Vec<Option<crate::ingress::HealthCounts>>,
    },
    Access {
        #[serde(default, skip_serializing_if = "crate::private::Path::relay")]
        path: crate::private::Path,
        version: u8,
        run: String,
        target: crate::private::Target,
        #[serde(default, skip_serializing_if = "Compression::is_auto")]
        compression: Compression,
    },
    AccessReady {},
    DirectProbe { ports: [u16; 2], tickets: Vec<[[u8; 16]; 2]> },
    DirectObserved {
        receipts: Vec<Option<[[u8; 16]; 2]>>,
        certificate: Vec<u8>,
    },
    DirectLanRequest {},
    DirectLanCandidate { candidates: Vec<direct::Candidate>, certificate: Vec<u8> },
    DirectPathProbe { local: usize, address: SocketAddr, challenge: [u8;16] },
    DirectPathReceipt { receipt: Option<[u8;16]> },
    DirectPeer {
        local: usize,
        address: SocketAddr,
        certificate: Vec<u8>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        lan: bool,
    },
    DirectResult { ready: bool },
    DirectCommit {
        #[serde(default, skip_serializing_if = "Compression::is_auto")]
        compression: Compression,
    },
    DirectFallback { reason: direct::Failure, relay: bool },
    CheckTcp { id: u64, service: String, timeout_ms: u64 },
    CheckedTcp { id: u64, connected: bool },
    Open {
        ticket: String,
        service: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<TcpStart>,
    },
    // Extension on a separate authenticated connection. Old peers still use
    // the original Login/Ready exchange and Open on the control stream.
    Standby {
        version: u8,
        run: String,
        pool_count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_revision: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit_revision: Option<u64>,
    },
    StandingBy {
        pool_count: usize,
    },
    Work {
        version: u8,
        run: String,
        ticket: String,
        service: String,
        backend_ready: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend: Option<Outcome>,
    },
    Begin {},
    BeginWithSource { source: SocketAddr, destination: SocketAddr },
    OidcRenew { token: String },
    OidcExpiry { expires: u64 },
    GatewayLeaf { revision: u64, fingerprint: [u8; 32] },
    Ping {},
    Pong {},
    // Stop admission first. Stream completion is acknowledged separately
    // because the access side may still be forwarding private traffic.
    Drain {},
    Draining {},
    Drained {},
}

async fn recv<R: AsyncRead + Unpin>(r: &mut R) -> Result<Message> {
    let size = r.read_u32().await? as usize;
    read_message(r, size).await
}

// EOF is a clean disconnect only between complete control frames.
async fn next_control<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Message>> {
    let mut header = [0; 4];
    let n = r.read(&mut header).await?;
    if n == 0 { return Ok(None); }
    r.read_exact(&mut header[n..]).await?;
    read_message(r, u32::from_be_bytes(header) as usize).await.map(Some)
}

async fn read_message<R: AsyncRead + Unpin>(r: &mut R, size: usize) -> Result<Message> {
    Ok(serde_json::from_slice(&read_body(r, size).await?)?)
}

async fn read_body<R: AsyncRead + Unpin>(r: &mut R, size: usize) -> Result<Vec<u8>> {
    ensure!(
        (1..=MAX_MESSAGE).contains(&size),
        "invalid native control frame size"
    );
    // A stalled opener must not reserve a full maximum-size frame on its prefix alone.
    let mut bytes = vec![0; size.min(4096)];
    r.read_exact(&mut bytes).await?;
    if bytes.len() < size {
        let received = bytes.len();
        bytes.resize(size, 0);
        r.read_exact(&mut bytes[received..]).await?;
    }
    Ok(bytes)
}

fn encode_control(msg: &Message) -> Result<Vec<u8>> {
    let mut frame = Vec::with_capacity(160);
    append_control(&mut frame, msg)?;
    Ok(frame)
}

fn append_control(frame: &mut Vec<u8>, msg: &Message) -> Result<()> {
    let offset = frame.len();
    frame.extend_from_slice(&[0; 4]);
    serde_json::to_writer(&mut *frame, msg)?;
    let size = frame.len() - offset - 4;
    ensure!(size <= MAX_MESSAGE, "native control frame needs {size} bytes, limit is {MAX_MESSAGE}");
    frame[offset..offset+4].copy_from_slice(&(size as u32).to_be_bytes());
    Ok(())
}

async fn send<W: AsyncWrite + Unpin>(w: &mut W, msg: &Message) -> Result<()> {
    write_control(w, &encode_control(msg)?).await
}

async fn write_control<W: AsyncWrite + Unpin>(w: &mut W, frame: &[u8]) -> Result<()> {
    timeout(DEADLINE, async {
        w.write_all(frame).await?;
        w.flush().await
    })
    .await??;
    Ok(())
}

fn new_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

// Probe suffix affects accounting only. The service generation and random ID remain intact.
const HTTP_PROBE_SUFFIX: &str = ".probe";

#[cfg(test)]
mod control_tests {
    use super::*;

    #[test]
    fn empty_control_messages_reject_unexpected_settings() {
        for kind in ["access_ready", "direct_lan_request", "begin", "ping", "pong", "drain", "draining", "drained"] {
            let expected = serde_json::json!({"type":kind});
            let msg: Message = serde_json::from_value(expected.clone()).unwrap();
            assert_eq!(serde_json::to_value(msg).unwrap(), expected);
            let extra = serde_json::json!({"type":kind,"compressed":true});
            assert!(serde_json::from_value::<Message>(extra).is_err(), "{kind}");
        }
    }

    #[tokio::test]
    async fn body_limits_framing_and_truncation() {
        let fixed = serde_json::to_vec(&Message::Denied { reason: String::new() }).unwrap().len();
        let mut stream = Vec::new();
        for n in [16_384, 16_385, MAX_MESSAGE] {
            let msg = Message::Denied { reason: "x".repeat(n - fixed) };
            let frame = encode_control(&msg).unwrap();
            assert_eq!(frame.len(), n + 4);
            assert_eq!(frame[..4], (n as u32).to_be_bytes());
            assert_eq!(frame[4..], serde_json::to_vec(&msg).unwrap());
            send(&mut stream, &msg).await.unwrap();
        }
        let original = stream.len();
        let oversized = Message::Denied { reason: "x".repeat(MAX_MESSAGE + 1 - fixed) };
        assert!(send(&mut stream, &oversized).await.is_err());
        assert_eq!(stream.len(), original);
        let mut reader = stream.as_slice();
        for n in [16_384, 16_385, MAX_MESSAGE] {
            assert!(matches!(next_control(&mut reader).await.unwrap(),
                Some(Message::Denied {reason}) if reason.len() + fixed == n));
        }
        assert!(next_control(&mut reader).await.unwrap().is_none());
        for n in [0, MAX_MESSAGE + 1, u32::MAX as usize] {
            let bytes = (n as u32).to_be_bytes();
            let mut reader = bytes.as_slice();
            assert!(recv(&mut reader).await.err().unwrap().to_string().contains("invalid native control"));
        }
        // One byte fits the length field but cannot carry a tagged message.
        let mut tiny = &b"\0\0\0\x01{}"[..];
        assert!(recv(&mut tiny).await.is_err());
        assert_eq!(tiny, b"}");
        for n in [1, 3, 4, 4099, 4100, original - 1] {
            let mut truncated = &stream[..n];
            while let Ok(msg) = next_control(&mut truncated).await {
                assert!(msg.is_some(), "truncated frame was accepted");
            }
        }
    }

    #[test]
    fn full_login_fits_even_with_escaped_names_and_all_overrides() {
        // A conservative envelope, including flags that are mutually exclusive in real configs.
        let name = "\\".repeat(128);
        let services = (0..MAX_SERVICES).map(|_| Offer {
            stream_start: false,
            direct: true, name: name.clone(), port: u16::MAX, assigned: None,
            kind: ServiceKind::Tcpmux, https_input: Some(crate::config::HttpsInput::Http),
            request_source: true, http_epoch: Some(u64::MAX), multiplex: Some(false), compression: Some(Compression::Auto), report_backend: true,
        }).collect();
        let access = (0..MAX_SERVICES).map(|_| crate::private::Target {
            provider: name.clone(), service: name.clone(), protocol: crate::private::Protocol::Tcp,
        }).collect();
        let login = Message::Login {
            auto_pool: false,
            work_format: WORK_FORMAT,
            version: VERSION, multiplex: true, compression: Compression::Off, services, access,
            dynamic_ports: true, dynamic_services: true, pool_count: Some(crate::config::MAX_POOL_COUNT),
            dynamic_pool_limit: true, auto_renew_device: true,
        };
        let len = encode_control(&login).unwrap().len() - 4;
        println!("conservative native login size: {len}/{MAX_MESSAGE}");
        assert!(len <= MAX_MESSAGE);
    }

    #[test]
    fn service_mode_is_independent_of_control_and_pool() {
        for default in [false, true] {
            let mut offers: Vec<Offer> = serde_json::from_str(r#"[{"name":"first","port":6000},{"name":"second","port":6001}]"#).unwrap();
            offers[1].multiplex = Some(!default);
            Offer::resolve(&mut offers, Compression::Off, default);
            assert!(Offer::needs_mux(&offers, default, false));
            assert_eq!(Offer::standby_mode(&offers, default), WorkMode::Independent);
            let mut wire = Offer::for_wire(&offers, Compression::Off, default);
            assert_eq!(wire[0].multiplex, None);
            assert_eq!(wire[1].multiplex, Some(!default));
            Offer::resolve(&mut wire, Compression::Off, default);
            assert!(wire == offers);
            assert_eq!(Offer::needs_mux(&offers[1..], default, false), !default);
        }
    }

    #[test]
    fn snapshot_omissions_preserve_explicit_auto_overrides() {
        for default in [Compression::Auto, Compression::On, Compression::Off] {
            let mut services: Vec<Offer> = serde_json::from_str(r#"[
                {"name":"inherited","port":6000},
                {"name":"explicit","port":6001,"compression":"auto"},
                {"name":"off","port":6002,"compression":"off"},
                {"name":"on","port":6003,"compression":"on"}
            ]"#).unwrap();
            Offer::resolve(&mut services, default, false);
            for revision in [1, 2] {
                let message = Message::Services { revision, compression: default, auto_pool: false,
                    services: Offer::for_wire(&services, default, false), pool_count: None };
                let json = serde_json::to_value(message).unwrap();
                assert_eq!(json.get("compression").is_none(), default == Compression::Auto);
                assert!(json["services"][0].get("compression").is_none());
                assert_eq!(json["services"][1].get("compression").is_none(), default == Compression::Auto);
                let Message::Services { compression, services: mut decoded, .. } =
                    serde_json::from_value(json).unwrap() else { unreachable!() };
                Offer::resolve(&mut decoded, compression, false);
                assert!(decoded == services);
                assert_eq!(decoded[1].policy(), Compression::Auto);
            }
        }
    }
}

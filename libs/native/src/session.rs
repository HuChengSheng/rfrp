//! Native TCP sessions authenticate control and work channels before decoding
//! any application frames. Gateway and agent select the transport locally.
mod agent;
mod backend;
pub use backend::{BackendMapping, BackendObservation};
use backend::Outcome;
mod channel;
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
pub use agent::{connect, connect_managed, connect_with_ready, connect_observed, AgentStatus, Ready, TargetReloader};
pub use gateway::{serve, GatewayCertificate, GrantReloader, PreparedServer};

const DEADLINE: Duration = Duration::from_secs(10);
const HEARTBEAT: Duration = Duration::from_secs(15);
const INACTIVITY: Duration = Duration::from_secs(50);
const VERSION: u8 = 1;
const MAX_MESSAGE: usize = 16 * 1024;
const MAX_SERVICES: usize = 64;
const MAX_FLOWS: usize = 128;

/// One control task updates these per-run counters. The admin plane samples
/// them without acquiring the gateway registry from the data path.
#[derive(Default)]
pub struct PoolStats {
    policy: std::sync::Mutex<PoolPolicy>,
    idle: AtomicUsize,
    prewarmed: AtomicU64,
    demand: AtomicU64,
    compression: std::sync::Mutex<SessionCompression>,
}

#[derive(Default, Clone, Copy, Serialize)]
struct PoolPolicy {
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

#[derive(Default, Clone, Copy, Serialize)]
struct SessionCompression {
    policy: Compression,
    revision: u64,
    dynamic: bool,
    pending_revision: Option<u64>,
}

impl PoolStats {
    pub fn snapshot(&self) -> serde_json::Value {
        let (policy, idle) = {
            let policy = self.policy.lock().unwrap();
            (*policy, self.idle.load(Ordering::Acquire))
        };
        let compression = *self.compression.lock().unwrap();
        serde_json::json!({
            "compression": compression,
            "pool_policy": policy,
            "pool_count": policy.requested.unwrap_or(0).min(policy.limit),
            "idle_work_connections": idle,
            "prewarmed_connections": self.prewarmed.load(Ordering::Relaxed),
            "on_demand_connections": self.demand.load(Ordering::Relaxed),
        })
    }
}

pub fn verify_client(config: &crate::config::ClientConfig) -> Result<()> {
    channel::AgentChannel::new(config, channel::AgentChannel::roots(config)?)?;
    Ok(())
}

pub fn verify_server(config: &crate::config::ServerConfig) -> Result<()> {
    channel::GatewayChannel::new(config)?;
    Ok(())
}

/// The owner of each guard is the corresponding live transport resource.
/// Dropping a guard retires the matching management record.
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
    fn proxy(&self, run: &str, name: &str, port: u16, compressed: bool) -> Box<dyn Send>;
    /// New admissions use the new policy. Existing connection guards retain
    /// their original codec and mapping identity.
    fn proxy_compression_changed(&self, _run: &str, _name: &str, _compressed: bool) {}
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
    fn connection_with_flow(&self, run: &str, name: &str, peer: SocketAddr, compressed: bool,
                            progress: std::sync::Arc<crate::codec::RelayProgress>,
                            backend: Option<BackendObservation>, _flow: &str) -> Box<dyn Send> {
        match backend {
            Some(obs) => self.connection_with_backend(run, name, peer, compressed, progress, obs),
            None => self.connection_with_progress(run, name, peer, compressed, progress),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    name: String,
    port: u16,
    compression: Compression,
    compressible: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    report_backend: bool,
}

impl Offer {
    // Only a codec change may share a live port. Neither a rename nor a
    // change in backend disclosure can inherit an existing registration.
    fn same_registration(&self, other: &Self) -> bool {
        self.port == other.port && self.name == other.name && self.report_backend == other.report_backend
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    Login {
        version: u8,
        services: Vec<Offer>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_ports: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_services: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_count: Option<usize>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_pool_limit: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_compression: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        auto_renew_device: bool,
    },
    DeviceRenewal {
        certificate: String,
    },
    Ready {
        version: u8,
        run: String,
        compression: Compression,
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
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dynamic_compression: bool,
    },
    PoolLimit {
        revision: u64,
        limit: usize,
    },
    PoolLimitAck {
        revision: u64,
    },
    Compression {
        revision: u64,
        compression: Compression,
    },
    CompressionAck {
        revision: u64,
    },
    Services {
        revision: u64,
        services: Vec<Offer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_count: Option<usize>,
    },
    ServicesResult {
        revision: u64,
        error: Option<String>,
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
    Open {
        ticket: String,
        service: String,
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
    Begin,
    Ping,
    Pong,
}

async fn recv<R: AsyncRead + Unpin>(r: &mut R) -> Result<Message> {
    let size = r.read_u32().await? as usize;
    ensure!(
        (1..=MAX_MESSAGE).contains(&size),
        "invalid native control frame size"
    );
    let mut bytes = vec![0; size];
    r.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn send<W: AsyncWrite + Unpin>(w: &mut W, msg: &Message) -> Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    ensure!(bytes.len() <= MAX_MESSAGE, "native control frame too large");
    timeout(DEADLINE, async {
        w.write_u32(bytes.len() as u32).await?;
        w.write_all(&bytes).await?;
        w.flush().await
    })
    .await??;
    Ok(())
}

fn new_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

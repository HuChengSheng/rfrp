pub mod bandwidth;
pub mod candidates;
pub mod dns;
pub mod header;
#[cfg(unix)]
pub mod unix;
mod socks5;
pub mod socks_client;
pub use socks5::Socks5;

use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, future::Future, io, net::SocketAddr, pin::Pin, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{net::{lookup_host, TcpStream, ToSocketAddrs}, time::timeout};

pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Credentials {
    username: [u8; 32],
    password: [u8; 32],
}

impl Credentials {
    pub fn configured(user: &str, password: &str) -> Option<Self> {
        (!user.is_empty() || !password.is_empty()).then(|| Self {
            username: Sha256::digest(user.as_bytes()).into(),
            password: Sha256::digest(password.as_bytes()).into(),
        })
    }

    pub fn matches(&self, user: &[u8], password: &[u8]) -> bool {
        let matched = Sha256::digest(user).as_slice().ct_eq(&self.username)
            & Sha256::digest(password).as_slice().ct_eq(&self.password);
        bool::from(matched)
    }
}

/// An frp client supplies its own resolver. The native allowlist always
/// applies to the resolved IP and port immediately before dialing.
pub trait Resolver: Send + Sync {
    fn lookup<'a>(&'a self, host: &'a str, port: u16)
        -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>;
}

#[derive(Clone)]
pub struct Destinations {
    allowed: Option<Arc<HashSet<SocketAddr>>>,
    resolver: Option<Arc<dyn Resolver>>,
}

impl Destinations {
    pub fn frp() -> Self { Self { allowed: None, resolver: None } }

    pub fn frp_with_resolver(resolver: Arc<dyn Resolver>) -> Self {
        Self { allowed: None, resolver: Some(resolver) }
    }

    async fn lookup(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        match &self.resolver {
            Some(resolver) => resolver.lookup(host,port).await,
            None => Ok(lookup_host((host,port)).await?.collect()),
        }
    }

    pub async fn connect_host(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        timeout(DIAL_TIMEOUT, async {
            self.connect_resolved(self.lookup(host,port).await?).await
        }).await.map_err(|_| io::ErrorKind::TimedOut)?
    }

    pub fn native(allowed: &[SocketAddr]) -> Result<Self> {
        ensure!(!allowed.is_empty() && allowed.iter().all(|a| a.port() != 0 && !a.ip().is_unspecified()),
                "allow_targets requires explicit IP addresses and nonzero ports");
        Ok(Self { allowed: Some(Arc::new(allowed.iter().copied().collect())), resolver: None })
    }

    pub async fn connect(&self, target: impl ToSocketAddrs) -> io::Result<TcpStream> {
        timeout(DIAL_TIMEOUT, async {
            self.connect_resolved(lookup_host(target).await?).await
        }).await.map_err(|_| io::ErrorKind::TimedOut)?
    }

    async fn connect_resolved(&self, addresses: impl IntoIterator<Item = SocketAddr>) -> io::Result<TcpStream> {
        let mut last_error = None;
        let mut denied = false;
        for addr in addresses {
            if self.allowed.as_ref().is_some_and(|allowed| !allowed.contains(&addr)) {
                denied = true;
                continue;
            }
            // Dial the checked address directly, with no second name resolution.
            match TcpStream::connect(addr).await {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| if denied {
            io::ErrorKind::PermissionDenied.into()
        } else { io::ErrorKind::AddrNotAvailable.into() }))
    }
}

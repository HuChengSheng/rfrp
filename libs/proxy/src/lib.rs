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
use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;
use std::{collections::HashSet, future::Future, io, net::SocketAddr, pin::Pin, sync::{Arc, LazyLock}, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{net::{lookup_host, TcpStream, ToSocketAddrs}, time::timeout};
use zeroize::Zeroizing;

pub const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Process-local credential comparison tag. Never persist it as a password hash.
pub struct Credentials(Zeroizing<[u8; 32]>);

impl Credentials {
    pub fn configured(user: &str, password: &str) -> Option<Self> {
        (!user.is_empty() || !password.is_empty()).then(|| Self::tag(user.as_bytes(), password.as_bytes()))
    }

    fn tag(user: &[u8], password: &[u8]) -> Self {
        // Independently registered members of a route group must compare equal.
        static SIGNER: LazyLock<Hmac<Sha256>> = LazyLock::new(|| {
            let mut key = Zeroizing::new([0u8; 32]);
            OsRng.fill_bytes(&mut *key);
            Hmac::new_from_slice(key.as_slice()).expect("valid HMAC key")
        });
        let mut mac = SIGNER.clone();
        mac.update(&(user.len() as u64).to_be_bytes());
        mac.update(user);
        mac.update(password);
        Self(Zeroizing::new(mac.finalize().into_bytes().into()))
    }

    pub fn matches(&self, user: &[u8], password: &[u8]) -> bool {
        self == &Self::tag(user, password)
    }
}

impl PartialEq for Credentials {
    fn eq(&self, other: &Self) -> bool {
        bool::from(self.0.as_slice().ct_eq(other.0.as_slice()))
    }
}

impl Eq for Credentials {}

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

#[cfg(test)]
mod tests {
    use super::Credentials;

    #[test]
    fn credentials_preserve_empty_fields_and_byte_boundaries() {
        let empty = String::new();
        let password = format!("{:032x}", rand::random::<u128>());
        let wrong = format!("{password}:extra");
        assert!(Credentials::configured("", &empty).is_none());
        for (user, password) in [("", &password), ("abc", &empty), ("用户", &wrong)] {
            let expected = Credentials::configured(user, password).unwrap();
            assert!(expected.matches(user.as_bytes(), password.as_bytes()));
            assert!(!expected.matches(b"", empty.as_bytes()));
            assert!(!expected.matches(b"other", password.as_bytes()));
            let changed = format!("{password}!");
            assert!(!expected.matches(user.as_bytes(), changed.as_bytes()));
        }
        // The concatenated bytes are identical. Moving the separator must change the tag.
        let expected = Credentials::configured(&password[..1], &password[1..]).unwrap();
        let (user, secret) = password.as_bytes().split_at(2);
        assert!(!expected.matches(user, secret));
    }
}

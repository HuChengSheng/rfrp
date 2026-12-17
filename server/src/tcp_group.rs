//! One real listener per TCP load-balancing group, owned by its registered members.
use crate::{config::Config, ports::Bound};
use anyhow::{ensure, Result};
use futures::future::poll_fn;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, Weak},
    task::Poll,
};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex as AsyncMutex;

pub enum Ingress {
    Exclusive(Bound<TcpListener>),
    Shared {
        socket: Weak<Bound<TcpListener>>,
        turn: Arc<AsyncMutex<()>>,
    },
}

impl Ingress {
    pub async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        match self {
            Self::Exclusive(listener) => listener.socket().accept().await,
            Self::Shared { socket, turn } => {
                // Tokio's listener keeps one accept waker. Queue members fairly and let
                // exactly one wait for readability. A waiting task must not pin the port.
                let _turn = turn.lock().await;
                poll_fn(|cx| match socket.upgrade() {
                    Some(listener) => listener.socket().poll_accept(cx),
                    None => Poll::Ready(Err(io::Error::other("TCP group closed"))),
                })
                .await
            }
        }
    }
}

struct Group {
    requested: u16,
    key_hash: [u8; 32],
    socket: Arc<Bound<TcpListener>>,
    turn: Arc<AsyncMutex<()>>,
    members: usize,
}

#[derive(Clone, Default)]
pub struct Groups {
    entries: Arc<Mutex<HashMap<String, Group>>>,
    // Serializes first-member binds. Removing a member never waits on I/O.
    creation: Arc<AsyncMutex<()>>,
}

pub struct Membership {
    groups: Groups,
    name: String,
}

impl Drop for Membership {
    fn drop(&mut self) {
        let mut groups = self.groups.entries.lock().unwrap();
        let group = groups.get_mut(&self.name).expect("live TCP group member");
        group.members -= 1;
        if group.members == 0 {
            groups.remove(&self.name);
        }
    }
}

impl Groups {
    #[cfg(test)]
    pub(crate) async fn hold_creation(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.creation.lock().await
    }

    pub async fn join(
        &self,
        cfg: &Config,
        proxy_name: &str,
        name: &str,
        key: &str,
        requested: u16,
    ) -> Result<(Membership, Ingress, u16)> {
        let key_hash: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        let _creation = self.creation.lock().await;
        if let Some(group) = self.entries.lock().unwrap().get_mut(name) {
            ensure!(
                group.requested == requested,
                "group should have same remote port"
            );
            ensure!(
                bool::from(group.key_hash.ct_eq(&key_hash)),
                "group auth failed"
            );
            return Ok(self.add_member(name, group));
        }
        let socket = cfg.allow_ports.bind(proxy_name, cfg.proxy_ip(), requested).await?;
        let mut group = Group {
            requested,
            key_hash,
            socket: Arc::new(socket),
            turn: Arc::default(),
            members: 0,
        };
        let member = self.add_member(name, &mut group);
        self.entries.lock().unwrap().insert(name.to_owned(), group);
        Ok(member)
    }

    fn add_member(&self, name: &str, group: &mut Group) -> (Membership, Ingress, u16) {
        group.members += 1;
        let ingress = Ingress::Shared {
            socket: Arc::downgrade(&group.socket),
            turn: group.turn.clone(),
        };
        (
            Membership {
                groups: self.clone(),
                name: name.into(),
            },
            ingress,
            group.socket.port(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn first_members_preference_survives_until_last_member_leaves() {
        let cfg: Config = toml::from_str("proxyBindAddr='127.0.0.1'").unwrap();
        let groups = Groups::default();
        let (first, _, port) = groups.join(&cfg, "a", "group", "key", 0).await.unwrap();
        let (second, _, _) = groups.join(&cfg, "b", "group", "key", 0).await.unwrap();
        drop(first);
        tokio::time::advance(std::time::Duration::from_secs(25 * 3600)).await;
        cfg.allow_ports.prune_history().await;
        assert!(TcpListener::bind(("127.0.0.1", port)).await.is_err());
        drop(second);
        let (_new, _, reused) = groups.join(&cfg, "a", "new-group", "key", 0).await.unwrap();
        assert_eq!(reused, port);
    }

    #[tokio::test]
    async fn concurrent_zero_port_registrations_share_a_socket_and_release_it_on_last_drop() {
        let cfg: Config = toml::from_str("proxyBindAddr='127.0.0.1'").unwrap();
        let groups = Groups::default();
        let (first, second) = tokio::join!(
            groups.join(&cfg, "first", "service", "key", 0),
            groups.join(&cfg, "second", "service", "key", 0)
        );
        let (a, old_acceptor, port) = first.unwrap();
        let (b, _other_acceptor, shared_port) = second.unwrap();
        assert_eq!(port, shared_port);
        assert!(groups.join(&cfg, "third", "service", "wrong", 0).await.is_err());
        drop(a);
        assert!(TcpListener::bind(("127.0.0.1", port)).await.is_err());
        drop(b);
        let (_c, _, port_again) = groups
            .join(&cfg, "third", "service", "different", port)
            .await
            .unwrap();
        assert_eq!(port_again, port);
        assert!(old_acceptor.accept().await.is_err());
    }
}

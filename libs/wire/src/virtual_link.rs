//! A process-local transport. The identity is a constraint, not a login credential.
use anyhow::{ensure, Context, Result};
use std::sync::Arc;
use tokio::{io::{duplex, DuplexStream}, sync::mpsc};

const PENDING: usize = 32;
const CAPACITY: usize = 64 * 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Identity {
    pub user: Arc<str>,
    pub client_id: Arc<str>,
}

#[derive(Clone)]
pub struct VirtualConnector {
    sender: mpsc::Sender<DuplexStream>,
    identity: Identity,
}

pub struct VirtualListener {
    receiver: mpsc::Receiver<DuplexStream>,
    identity: Identity,
}

pub fn channel(user: &str, client_id: &str) -> Result<(VirtualConnector, VirtualListener)> {
    ensure!(!client_id.trim().is_empty() && user.len() <= 512 && client_id.len() <= 512
        && !user.chars().chain(client_id.chars()).any(char::is_control),
        "invalid virtual client identity");
    let identity = Identity { user: user.into(), client_id: client_id.into() };
    let (sender, receiver) = mpsc::channel(PENDING);
    Ok((VirtualConnector { sender, identity: identity.clone() }, VirtualListener { receiver, identity }))
}

impl VirtualConnector {
    pub fn identity(&self) -> &Identity { &self.identity }

    /// A closed listener cannot be replaced on this channel.
    pub async fn closed(&self) { self.sender.closed().await; }

    pub async fn connect(&self) -> Result<DuplexStream> {
        // Reserve capacity before allocating the two buffers.
        let slot = self.sender.reserve().await.context("virtual listener closed")?;
        let (local, remote) = duplex(CAPACITY);
        slot.send(remote);
        Ok(local)
    }
}

impl VirtualListener {
    pub fn identity(&self) -> &Identity { &self.identity }

    pub async fn accept(&mut self) -> Option<DuplexStream> {
        self.receiver.recv().await
    }
}

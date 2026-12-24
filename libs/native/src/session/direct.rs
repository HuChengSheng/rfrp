//! A private link keeps its existing gateway lease. Only its data path
//! may change, exactly once, before either side consumes application bytes.
mod discovery;
mod lan;
mod peer;

use super::{channel::Wire, recv, send, Message, DEADLINE};
use crate::{
    codec::{Compression, RelayStats},
    config::ClientConfig,
    private::Path,
};
use anyhow::{bail, ensure, Context, Result};
pub(super) use discovery::{Broker, Discovery};
pub(super) use lan::Candidate;
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

#[derive(Clone, Copy, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub(super) enum Failure {
    SshRelayOnly,
    Disabled,
    Discovery,
    MappingChanged,
    AddressFamily,
    Handshake,
    Cooldown,
}

struct Endpoint {
    local: usize,
    address: SocketAddr,
    certificate: Vec<u8>,
}

async fn observed(wire: &mut Wire, broker: &Broker) -> Result<Result<Vec<Endpoint>, Failure>> {
    let (request, registrations) = broker.request()?;
    send(wire, &request).await?;
    let Message::DirectObserved {
        receipts,
        certificate,
    } = recv(wire).await?
    else {
        bail!("missing direct observation")
    };
    ensure!(
        receipts.len() <= registrations.len() && certificate.len() <= 1024,
        "invalid direct observations"
    );
    let mut endpoints = Vec::new();
    let mut reason = Failure::Discovery;
    for (local, (registration, receipt)) in registrations.iter().zip(receipts).enumerate() {
        let Some(receipt) = receipt else { continue };
        ensure!(!certificate.is_empty(), "missing direct identity");
        match registration.verify(receipt) {
            Ok(address) => endpoints.push(Endpoint {
                local,
                address,
                certificate: certificate.clone(),
            }),
            Err(Failure::MappingChanged) => reason = Failure::MappingChanged,
            Err(_) => {}
        }
    }
    Ok(if endpoints.is_empty() {
        Err(reason)
    } else {
        Ok(endpoints)
    })
}

async fn introduce(wire: &mut Wire, local: usize, peer: &Endpoint, lan: bool) -> Result<bool> {
    send(
        wire,
        &Message::DirectPeer {
            local,
            address: peer.address,
            certificate: peer.certificate.clone(),
            lan,
        },
    )
    .await?;
    let Message::DirectResult { ready } = recv(wire).await? else {
        bail!("missing direct result")
    };
    Ok(ready)
}

async fn attempt(
    provider: &mut Wire,
    visitor: &mut Wire,
    left: &Endpoint,
    right: &Endpoint,
    lan: bool,
) -> Result<bool> {
    let (a, b) = tokio::try_join!(
        introduce(provider, left.local, right, lan),
        introduce(visitor, right.local, left, lan)
    )?;
    Ok(a && b)
}

async fn pair(
    broker: &Broker,
    provider: &mut Wire,
    visitor: &mut Wire,
    try_lan: bool,
) -> Result<Result<(), Failure>> {
    // The authenticated transport already identifies the source IP. Do not
    // reserve observation tickets or send UDP to the gateway for a LAN hit.
    let start = tokio::time::Instant::now();
    if try_lan && lan::confirm(provider, visitor).await? {
        return Ok(Ok(()));
    }
    let mut rejected = Vec::new();
    let mut checks = 0;
    for round in 0..MAPPED_ROUNDS {
        // Quinn takes ownership of a UDP socket. A second handshake gets
        // fresh sockets, discovery tickets and identities on both ends.
        let (left, right) = tokio::try_join!(observed(provider, broker), observed(visitor, broker))?;
        let (left, right) = match (left, right) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => return Ok(Err(e)),
        };
        let mut pairs = Vec::new();
        for a in &left {
            for b in &right {
                if a.address.is_ipv4() == b.address.is_ipv4() {
                    pairs.push((a, b));
                }
            }
        }
        if pairs.is_empty() {
            return Ok(Err(Failure::AddressFamily));
        }
        pairs.sort_by_key(|(a, b)| (a.local.max(b.local), a.local.abs_diff(b.local)));
        let multi = pairs.len() > 1 || round > 0;
        let mut retry = false;
        let mut pairs = pairs.into_iter().peekable();
        while let Some((a, b)) = pairs.next() {
            if rejected.contains(&(a.local, b.local)) {
                continue;
            }
            // Never abandon a partial frame. Reserve time for QUIC and
            // the gateway decision before starting another check.
            if checks == MAX_PATH_CHECKS || start.elapsed() >= Duration::from_secs(5) {
                return Ok(Err(Failure::Handshake));
            }
            checks += 1;
            rejected.push((a.local, b.local));
            if multi && !lan::reachable(provider, visitor, a, b).await? {
                continue;
            }
            if attempt(provider, visitor, a, b, false).await? {
                return Ok(Ok(()));
            }
            retry = pairs.peek().is_some()
                && checks < MAX_PATH_CHECKS
                && start.elapsed() < Duration::from_secs(4);
            break;
        }
        if !retry {
            break;
        }
    }
    Ok(Err(Failure::Handshake))
}

const MAPPED_ROUNDS: usize = 2;
const MAX_PATH_CHECKS: usize = 6;

pub(super) async fn coordinate(
    broker: Option<&Broker>,
    provider: &mut Wire,
    visitor: &mut Wire,
    path: Path,
    visitor_mode: Compression,
    try_lan: bool,
) -> Result<bool> {
    // A partially read negotiation frame must never be interpreted as payload.
    let outcome = match broker {
        Some(broker) => {
            timeout(
                Duration::from_secs(8),
                pair(broker, provider, visitor, try_lan),
            )
            .await??
        }
        None => Err(Failure::Disabled),
    };
    match outcome {
        Ok(()) => {
            let commit = Message::DirectCommit {
                compression: visitor_mode,
            };
            tokio::try_join!(send(provider, &commit), send(visitor, &commit))?;
            Ok(true)
        }
        Err(reason) => {
            let relay = path == Path::Auto;
            let result = Message::DirectFallback { reason, relay };
            send(visitor, &result).await?;
            ensure!(relay, "direct-only private connection unavailable");
            // Without a broker the provider is waiting for a normal relay.
            if broker.is_some() {
                send(provider, &result).await?;
            } else {
                send(provider, &Message::Begin {}).await?;
            }
            Ok(false)
        }
    }
}

async fn finished(wire: &mut Wire) -> Result<()> {
    ensure!(
        wire.read_u8().await? == 1,
        "unexpected data on private lease"
    );
    Ok(())
}

pub(super) async fn hold(provider: &mut Wire, visitor: &mut Wire) -> Result<()> {
    tokio::try_join!(finished(provider), finished(visitor))?;
    tokio::try_join!(provider.write_u8(1), visitor.write_u8(1))?;
    tokio::try_join!(provider.flush(), visitor.flush())?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Ptcp,
    Vnet,
}

pub(super) struct Link {
    pub(super) lan: bool,
    pub(super) compression: Compression,
    streams: peer::Streams,
    lease: Wire,
    _transport: peer::Transport,
}

impl Link {
    pub async fn network(
        mut self,
        net: &crate::vnet::Network,
        peer: std::net::IpAddr,
        limit: Option<&rfrp_proxy::bandwidth::Limiter>,
    ) -> Result<RelayStats> {
        tokio::select! {
            biased;
            _ = self.lease.read_u8() => bail!("private network lease ended"),
            result = net.link_with_udp(&mut self.streams.main, self.streams.udp.as_deref_mut(),
                peer, self.compression, limit) => result,
        }
    }

    pub async fn transfer_tcp(
        self, socket: tokio::net::TcpStream, limit: Option<&rfrp_proxy::bandwidth::Limiter>,
        progress: Option<&crate::codec::RelayProgress>,
    ) -> Result<RelayStats> {
        let mut endpoint = crate::codec::TcpEndpoint::new(socket);
        let result = self.transfer(&mut endpoint, limit, progress).await;
        endpoint.finish(result)
    }

    // Keep QUIC alive until both participants have retired their data stream.
    // Lease cancellation wins even on an otherwise idle direct stream.
    pub async fn transfer<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        mut self,
        socket: S,
        limit: Option<&rfrp_proxy::bandwidth::Limiter>,
        progress: Option<&crate::codec::RelayProgress>,
    ) -> Result<RelayStats> {
        let stats = tokio::select! {
            biased;
            _ = self.lease.read_u8() => bail!("private direct lease ended"),
            result = crate::codec::transfer(socket, &mut self.streams.main, self.compression, progress, limit) => result,
        };
        // Reuse the lease barrier for an explicit RESET so dropping the
        // direct endpoint does not discard it before the peer can read it.
        let budget = match &stats {
            Ok(_) => DEADLINE,
            Err(err) if crate::codec::failure(err).and_then(|f| f.reason()).is_some() =>
                crate::codec::RESET_TIMEOUT,
            Err(_) => return stats,
        };
        timeout(budget, async {
            self.lease.write_u8(1).await?;
            self.lease.flush().await?;
            finished(&mut self.lease).await
        })
        .await??;
        stats
    }
}

pub(super) enum Choice {
    Direct(Link),
    Relay(Wire, Failure),
    Refused(Failure),
}

pub(super) async fn negotiate(
    wire: Wire,
    cfg: &ClientConfig,
    gateway: Option<SocketAddr>,
    first: Message,
    kind: Kind,
    requested: Option<Compression>,
) -> Result<Choice> {
    let addr = gateway.context("missing authenticated gateway address")?;
    timeout(DEADLINE, decide(wire, cfg, addr, first, kind, requested))
        .await
        .context("private path negotiation timeout")?
}

async fn connect(
    wire: &mut Wire,
    identity: &peer::Identity,
    socket: tokio::net::UdpSocket,
    address: SocketAddr,
    certificate: Vec<u8>,
    provider: bool,
    lan: bool,
) -> Result<Option<(peer::Streams, peer::Transport)>> {
    let budget = if lan {
        Duration::from_millis(700)
    } else {
        Duration::from_secs(2)
    };
    let candidate = timeout(
        budget,
        identity.connect(socket, address, certificate, provider),
    )
    .await
    .ok()
    .and_then(Result::ok);
    send(
        wire,
        &Message::DirectResult {
            ready: candidate.is_some(),
        },
    )
    .await?;
    Ok(candidate)
}

async fn decide(
    mut wire: Wire,
    cfg: &ClientConfig,
    gateway: SocketAddr,
    first: Message,
    kind: Kind,
    requested: Option<Compression>,
) -> Result<Choice> {
    // Only the visitor made an Access request. The provider receives that
    // request's policy on commit and keeps its relay settings on fallback.
    let provider = requested.is_none();
    if let Message::DirectFallback { reason, relay } = first {
        return Ok(if relay {
            Choice::Relay(wire, reason)
        } else {
            Choice::Refused(reason)
        });
    }
    let mut result = first;
    let mut candidate = None;
    let mut used_lan = false;
    ensure!(
        !cfg.dial.proxied(),
        "direct access cannot bypass a transport proxy"
    );
    let interfaces = lan::Interfaces::discover(gateway, cfg).await;
    if let Message::DirectLanRequest {} = result {
        let mut sockets = interfaces.sockets().await;
        let candidates = sockets.iter().flatten().map(|s| s.candidate).collect();
        let identity = (!sockets.is_empty())
            .then(|| peer::Identity::new(kind))
            .transpose()?;
        send(
            &mut wire,
            &Message::DirectLanCandidate {
                candidates,
                certificate: identity.as_ref().map(|i| i.der()).unwrap_or_default(),
            },
        )
        .await?;
        result = recv(&mut wire).await?;
        let mut attempts = 0;
        while let Message::DirectPathProbe {
            local,
            address,
            challenge,
        } = result
        {
            attempts += 1;
            ensure!(attempts <= lan::MAX_PAIRS, "too many LAN challenges");
            drop(candidate.take());
            let socket = sockets
                .get_mut(local)
                .and_then(Option::take)
                .context("invalid LAN socket")?;
            let receipt = socket.check(address, challenge, &interfaces).await;
            send(&mut wire, &Message::DirectPathReceipt { receipt }).await?;
            result = recv(&mut wire).await?;
            if let Message::DirectPeer {
                local: selected,
                address: peer,
                certificate,
                lan: true,
            } = result
            {
                ensure!(
                    receipt.is_some() && selected == local && peer == address,
                    "unconfirmed LAN address"
                );
                candidate = connect(
                    &mut wire,
                    identity.as_ref().context("missing LAN identity")?,
                    socket.socket,
                    peer,
                    certificate,
                    provider,
                    true,
                )
                .await?;
                used_lan = true;
                result = recv(&mut wire).await?;
            }
        }
    }
    let mut rounds = 0;
    let mut checks = 0;
    while let Message::DirectProbe { ports, tickets } = result {
        rounds += 1;
        ensure!(
            rounds <= MAPPED_ROUNDS,
            "too many direct observation rounds"
        );
        drop(candidate.take());
        used_lan = false;
        let mut sockets = discovery::probe(&interfaces, gateway, ports, tickets).await?;
        let receipts = sockets
            .iter()
            .map(|s| s.as_ref().map(|(_, r)| *r))
            .collect();
        let identity = peer::Identity::new(kind)?;
        send(
            &mut wire,
            &Message::DirectObserved {
                receipts,
                certificate: identity.der(),
            },
        )
        .await?;
        result = recv(&mut wire).await?;
        let mut verified = None;
        let previous_checks = checks;
        while let Message::DirectPathProbe {
            local,
            address,
            challenge,
        } = result
        {
            checks += 1;
            ensure!(checks <= MAX_PATH_CHECKS, "too many direct path checks");
            let (socket, _) = sockets
                .get(local)
                .and_then(Option::as_ref)
                .context("missing UDP observation")?;
            let receipt = lan::check_path(socket, address, challenge, true).await;
            verified = receipt.map(|_| (local, address));
            send(&mut wire, &Message::DirectPathReceipt { receipt }).await?;
            result = recv(&mut wire).await?;
        }
        if let Message::DirectPeer {
            local,
            address,
            certificate,
            lan: false,
        } = result
        {
            ensure!(
                checks == previous_checks || verified == Some((local, address)),
                "unconfirmed UDP path"
            );
            let (socket, _) = sockets
                .get_mut(local)
                .and_then(Option::take)
                .context("missing UDP observation")?;
            candidate = connect(
                &mut wire,
                &identity,
                socket,
                address,
                certificate,
                provider,
                false,
            )
            .await?;
            result = recv(&mut wire).await?;
        }
    }
    match result {
        Message::DirectCommit { compression } => {
            let (streams, transport) = candidate.context("unconfirmed private direct path")?;
            ensure!(
                requested.is_none_or(|mode| mode == compression),
                "direct compression mismatch"
            );
            if kind == Kind::Vnet {
                use crate::diagnostics::{Fields, Level};
                let code = if streams.udp.is_some() { "vnet_split" } else { "vnet_single" };
                cfg.logger.event(Level::Debug, "vnet_transport", Fields::code(code));
            }
            Ok(Choice::Direct(Link {
                lan: used_lan,
                compression,
                streams,
                lease: wire,
                _transport: transport,
            }))
        }
        Message::DirectFallback { reason, relay } => Ok(if relay {
            Choice::Relay(wire, reason)
        } else {
            Choice::Refused(reason)
        }),
        _ => bail!("unexpected private direct decision"),
    }
}

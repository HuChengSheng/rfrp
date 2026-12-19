//! Public TCP/UDP allocation. History is only a reconnect hint. Ownership
//! belongs to the bound socket and ends when the last route drops it.
use super::{routes::Listener, *};
use std::collections::{HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::IpAddr;

const HISTORY: usize = 1024;
const MAX_BINDS: usize = 256;

struct Entry {
    owner: String,
    name: String,
    kind: ServiceKind,
    port: u16,
}

impl Entry {
    fn matches(&self, owner: &str, offer: &Offer) -> bool {
        self.kind == offer.kind && self.owner == owner && self.name == offer.name
    }
}

pub(super) struct Allocator {
    ip: IpAddr,
    reserved: HashSet<u16>,
    ssh: HashSet<u16>,
    history: Mutex<VecDeque<Entry>>,
}

impl Allocator {
    pub(super) fn new(control: u16, config: &ServerConfig) -> Self {
        let mut reserved = HashSet::from(config.listener_ports());
        reserved.insert(control);
        reserved.extend(config.direct_ports.into_iter().flatten());
        reserved.extend(config.routes.iter().map(|route| route.port));
        let ssh = config.ssh.iter().flat_map(|cfg|cfg.reserved_ports()).collect();
        Self { ip: config.proxy_bind, reserved, ssh, history: Mutex::default() }
    }

    fn reserved(&self, kind: ServiceKind, port: u16) -> bool {
        self.reserved.contains(&port) || (kind.is_tcp() && self.ssh.contains(&port))
    }

    // Called only after publication. No history lock spans a bind or any I/O.
    pub(super) fn confirm(&self, owner: &str, offers: &[Offer]) -> Vec<u16> {
        let mut assigned = Vec::new();
        for offer in offers {
            let Some(port) = offer.assigned else { continue };
            assigned.push(port);
            let mut history = self.history.lock().unwrap();
            if let Some(index) = history.iter().position(|e| e.matches(owner, offer)) {
                history.remove(index);
            } else if history.len() == HISTORY {
                history.pop_back();
            }
            history.push_front(Entry {
                owner: owner.to_owned(), name: offer.name.clone(), kind: offer.kind, port,
            });
        }
        assigned
    }

    // Claim all eligible hints in the batch before making any fresh choice.
    // An earlier service may have lost its previous port to another process.
    pub(super) fn reserve_hint(
        &self,
        grant: &Grant,
        owner: &str,
        offer: &Offer,
        used: &mut HashSet<(ServiceKind, u16)>,
    ) -> Option<u16> {
        let port = self.history.lock().unwrap().iter()
            .find(|e| e.matches(owner, offer))?.port;
        (grant.allows(port) && !self.reserved(offer.kind, port) && used.insert((offer.kind, port)))
            .then_some(port)
    }

    pub(super) async fn bind(
        &self,
        grant: &Grant,
        offer: &Offer,
        hint: Option<u16>,
        used: &mut HashSet<(ServiceKind, u16)>,
    ) -> Result<Listener> {
        let allowed = grant.allowed_ports();
        ensure!(!allowed.is_empty(), "no port available for automatic assignment");
        // Rotate inside the allowlist, including sparse device grants. Bound
        // kernel calls even if another process occupies a large range.
        let start = rand::random::<usize>() % allowed.len();
        let candidates = allowed[start..].iter().chain(&allowed[..start]).copied();
        let available = candidates.filter(|&port| {
            !self.reserved(offer.kind, port) && !used.contains(&(offer.kind, port))
        });
        for port in hint.into_iter().chain(available).take(MAX_BINDS) {
            match Listener::direct(self.ip, port, offer.kind).await {
                Ok(listener) => {
                    used.insert((offer.kind, port));
                    return Ok(listener);
                }
                Err(e) if matches!(e.kind(), ErrorKind::AddrInUse | ErrorKind::PermissionDenied) => {}
                Err(e) => return Err(e).context("cannot bind service port automatically"),
            }
        }
        bail!("no port available for automatic assignment")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_reservations_only_exclude_tcp() {
        let cfg=ServerConfig::parse(std::path::Path::new("rfrps.toml"),r#"
            [auth]
            method="token"
            token="sample-internal-test-key"
            [ssh]
            listen="127.0.0.1:2222"
            host_key_file="host"
            [[ssh.users]]
            name="studio"
            public_key_file="studio.pub"
            ports=[6000]
        "#).unwrap();
        let allocator=Allocator::new(7443,&cfg);
        for port in [2222,6000] {
            assert!(allocator.reserved(ServiceKind::Tcp,port));
            assert!(!allocator.reserved(ServiceKind::Udp,port));
        }
    }
}

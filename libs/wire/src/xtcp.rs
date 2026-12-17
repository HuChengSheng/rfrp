//! Shared bounds for rfrp's optional, measured XTCP listeners.
use std::net::SocketAddrV4;

pub const EXTRA_LISTENERS: usize = 4;

// The stock coordinator forwards only the address list. Rust coordinators
// distinguish measurements on one socket from independent listeners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Observed,
    Listeners,
    Step,
    PredictedStep,
    PredictedRegular,
}

// A sender may see no usable LAN address while the receiver is still
// waiting for a LAN reply. Keep the two phases aligned across rfrps/rfrpc.
pub const LAN_WAIT_MS: u64 = 600;
pub const LAN_STAGGER_MS: u64 = 150;

// Attempt an extra measurement only when the first pair is outside
// frp's regular window and a further step fits the UDP port space.
pub fn next_mapping(first: SocketAddrV4, second: SocketAddrV4) -> Option<SocketAddrV4> {
    bounded_next(first, second, 6..=32)
}

pub fn regular_next(observations: &[SocketAddrV4]) -> Option<SocketAddrV4> {
    let &[first, second] = observations else { return None };
    bounded_next(first, second, 1..=5)
}

fn bounded_next(first: SocketAddrV4, second: SocketAddrV4, steps: std::ops::RangeInclusive<i32>) -> Option<SocketAddrV4> {
    let ip = first.ip();
    let delta = i32::from(second.port()) - i32::from(first.port());
    if ip != second.ip() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast()
        || ip.is_link_local() || ip.is_loopback()
        || first.port().min(second.port()) < 1024 || !steps.contains(&delta.abs())
    {
        return None;
    }
    let port = u16::try_from(i32::from(second.port()) + delta).ok()?;
    (port >= 1024).then_some(SocketAddrV4::new(*ip, port))
}

pub fn confirmed_step(observations: &[SocketAddrV4]) -> Option<SocketAddrV4> {
    let &[a, b, c] = observations else { return None };
    if next_mapping(a, b)? != c { return None; }
    next_mapping(b, c)
}

pub fn irregular(a: SocketAddrV4, b: SocketAddrV4) -> bool {
    a.ip() != b.ip() || a.port().abs_diff(b.port()) > 5
}

/// Only the initial two observations may introduce egress addresses.
/// The same endpoint may occur twice in a fixed primary pair, never
/// in a list with additional listeners.
pub fn valid_listener_set(mapped: &[SocketAddrV4]) -> bool {
    let [first, second, rest @ ..] = mapped else { return false };
    // Ordinary stable or regular observations use the normal mode 0/1/3
    // path, including local-only deployments. No extra socket is present.
    if rest.is_empty() && !irregular(*first, *second) { return true; }
    if rest.len() > EXTRA_LISTENERS || mapped.iter().any(|addr| {
        let ip = addr.ip();
        addr.port() == 0 || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast()
            || ip.is_link_local() || ip.is_loopback()
    }) {
        return false;
    }
    irregular(*first, *second)
        && rest.iter().enumerate().all(|(i, addr)| {
            (addr.ip() == first.ip() || addr.ip() == second.ip())
                && !mapped[..i + 2].contains(addr)
        })
}

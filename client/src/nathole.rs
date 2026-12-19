//! Discover IPv4 mappings from two STUN endpoints using the same UDP socket.
use anyhow::{ensure, Context, Result};
use frp_wire::xtcp::next_mapping;
use ipnet::Ipv4Net;
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{net::UdpSocket, time::{timeout, timeout_at, Instant}};

const COOKIE: u32 = 0x2112_a442;
const TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_AFTER: Duration = Duration::from_millis(350);
const DISCOVERY_LIMIT: Duration = Duration::from_secs(4);
const MAX_SERVERS: usize = 3;
pub const DEFAULT_STUN: &str = "stun.easyvoip.com:3478";
#[cfg(feature = "standalone")]
pub const HELP: &str = "\
Usage: rfrpc nat discover [--stun HOST:PORT] [--stun-secondary HOST:PORT] [-l HOST:PORT] [-c FILE] [-j]
       rfrpc [-c FILE] [--mode frp] nathole discover [options]

Compare the IPv4 UDP mappings observed by two STUN endpoints on one local socket.
  --stun, --nat_hole_stun_server HOST:PORT     Override natHoleStunServer
  -s, --stun-secondary HOST:PORT              Override rfrpStunSecondary instead of using the advertised alternate
  -l, --bind, --nat_hole_local_addr HOST:PORT  Select the local IPv4 socket (also accepts :PORT)
  -c, --config FILE                           Read STUN settings and dnsServer
      --mode frp                              Select the frpc configuration format
      --stun-retry[=true|false]               Retry lost bindings and try up to three IPv4 servers
  -j, --json                                  Print the result as JSON
  -h, --help                                  Show this help

Set both servers explicitly when the first service has no alternate address.
The two services must resolve to distinct IPv4 endpoints. Use only authorized services.
For the running client's last observation without a new probe, use path or st -t xtcp.
Example: rfrpc nat discover --stun stun-a.example:3478 -s stun-b.example:3478 -j";

pub fn usable(addr: SocketAddrV4) -> bool {
    addr.port() != 0
        && !addr.ip().is_unspecified()
        && !addr.ip().is_broadcast()
        && !addr.ip().is_multicast()
}

fn endpoint(bytes: &[u8], xor: u32) -> Result<SocketAddrV4> {
    ensure!(
        bytes.len() == 8 && bytes[1] == 1,
        "expected an IPv4 STUN address"
    );
    let port = u16::from_be_bytes([bytes[2], bytes[3]]) ^ (xor >> 16) as u16;
    let ip = u32::from_be_bytes(bytes[4..8].try_into()?) ^ xor;
    let addr = SocketAddrV4::new(Ipv4Addr::from(ip), port);
    ensure!(usable(addr), "invalid STUN endpoint");
    Ok(addr)
}

struct Binding {
    mapped: SocketAddrV4,
    alternate: Option<SocketAddrV4>,
}

fn decode(packet: &[u8], use_advertised: bool) -> Result<Binding> {
    ensure!(
        packet.len() >= 20 && packet[..2] == [1, 1],
        "expected STUN Binding success"
    );
    let size = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    ensure!(
        size.is_multiple_of(4) && packet.len() == 20 + size,
        "invalid STUN message size"
    );
    let mut attrs = &packet[20..];
    let (mut mapped, mut xor_mapped, mut other, mut changed) = (None, None, None, None);
    while !attrs.is_empty() {
        let kind = u16::from_be_bytes([attrs[0], attrs[1]]);
        let len = u16::from_be_bytes([attrs[2], attrs[3]]) as usize;
        let value = attrs.get(4..4 + len).context("truncated STUN attribute")?;
        match kind {
            0x0001 if mapped.is_none() => mapped = Some(value),
            0x0020 if xor_mapped.is_none() => xor_mapped = Some(value),
            0x0005 if changed.is_none() => changed = Some(value),
            0x802c if other.is_none() => other = Some(value),
            _ => {}
        }
        attrs = attrs
            .get(4 + len.next_multiple_of(4)..)
            .context("truncated STUN padding")?;
    }
    Ok(Binding {
        // v0.72.0 uses the first occurrence of each attribute and decodes
        // only the preferred one, even when a legacy attribute came first.
        mapped: match xor_mapped {
            Some(value) => endpoint(value, COOKIE)?,
            None => endpoint(mapped.context("STUN response has no mapped address")?, 0)?,
        },
        alternate: if use_advertised {
            other.or(changed).map(|value| endpoint(value, 0)).transpose()?
        } else { None },
    })
}

#[derive(Clone, Copy, Default, serde::Serialize)]
pub(crate) struct Stats {
    #[serde(skip_serializing_if = "Option::is_none")]
    step_check: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    configured_pairs_tried: Option<u8>,
    servers_tried: u8,
    requests: u8,
    retransmissions: u8,
}

async fn binding(socket: &UdpSocket, server: SocketAddrV4, retry: bool, use_advertised: bool,
                 stats: &mut Stats) -> Result<Binding> {
    ensure!(usable(server), "invalid STUN server address");
    let exchange = async {
        let mut request = [0u8; 20];
        request[1] = 1;
        request[4..8].copy_from_slice(&COOKIE.to_be_bytes());
        OsRng.fill_bytes(&mut request[8..]);
        socket.send_to(&request, server).await?;
        stats.requests += 1;
        let mut repeat = retry;
        let resend = tokio::time::sleep(RETRY_AFTER);
        tokio::pin!(resend);
        let mut buffer = [0u8; 2048];
        loop {
            let (len, source) = tokio::select! {
                biased;
                _ = &mut resend, if repeat => {
                    repeat = false;
                    socket.send_to(&request, server).await?;
                    stats.requests += 1;
                    stats.retransmissions += 1;
                    continue;
                }
                received = socket.recv_from(&mut buffer) => received?,
            };
            if source == SocketAddr::V4(server) && len >= 20 && buffer[4..20] == request[4..20]
                && matches!(&buffer[..2], [1, 1] | [1, 17]) {
                ensure!(buffer[1] == 1, "STUN Binding rejected by server");
                ensure!(len < buffer.len(), "oversized STUN response");
                return decode(&buffer[..len], use_advertised);
            }
        }
    };
    timeout(TIMEOUT, exchange)
        .await
        .with_context(|| format!("STUN request to {server} timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xtcp_stun_selects_only_the_first_preferred_address_attributes() {
        let mut packet = vec![0u8; 20];
        packet[0..2].copy_from_slice(&[1, 1]);
        let addr = |ip: u8, port: u16, mask: u32| {
            let mut value = vec![0, 1];
            value.extend_from_slice(&(port ^ ((mask >> 16) as u16)).to_be_bytes());
            value.extend_from_slice(&(u32::from(Ipv4Addr::new(192,0,2,ip)) ^ mask).to_be_bytes());
            value
        };
        for (kind, data) in [
            (1u16, vec![0;4]), (5, vec![0;4]), (32, addr(1,5555,COOKIE)),
            (32, addr(2,6666,COOKIE)), (0x802c, addr(3,3479,0)), (0x802c, vec![0;4]),
        ] {
            packet.extend_from_slice(&kind.to_be_bytes());
            packet.extend_from_slice(&(data.len() as u16).to_be_bytes());
            packet.extend(data);
        }
        let length = (packet.len() - 20) as u16;
        packet[2..4].copy_from_slice(&length.to_be_bytes());
        let answer = decode(&packet, true).unwrap();
        assert_eq!(answer.mapped, "192.0.2.1:5555".parse().unwrap());
        assert_eq!(answer.alternate, Some("192.0.2.3:3479".parse().unwrap()));
        // The first preferred attribute is authoritative even on a bad family.
        packet[41] = 2;
        assert!(decode(&packet, true).is_err());
    }

    #[test]
    fn xtcp_third_mapping_requires_consistent_bounded_steps() {
        use frp_wire::xtcp::confirmed_step;
        let public = |port| SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), port);
        for ports in [[5000, 5017, 5034, 5051], [5000, 4994, 4988, 4982],
                      [5010, 4978, 4946, 4914], [5000, 5032, 5064, 5096]] {
            let [a,b,c,d] = ports.map(public);
            assert_eq!(confirmed_step(&[a,b,c]), Some(d));
            assert_eq!(confirmed_step(&[a,b]), None);
            assert_eq!(confirmed_step(&[a,b,c,d]), None);
            assert_eq!(confirmed_step(&[a,b,SocketAddrV4::new(Ipv4Addr::LOCALHOST,c.port())]), None);
        }
        for ports in [[5000,5005,5010], [5000,5033,5066], [5000,5017,5017],
                      [5000,5017,5000], [5000,5017,5033], [65510,65520,65530],
                      [1050,1040,1030], [1014,1024,1034]] {
            assert_eq!(confirmed_step(&ports.map(public)), None);
        }
    }

    #[test]
    fn xtcp_stun_explicit_pair_rejects_duplicate_or_unusable_endpoints() {
        for (first, second) in [
            ("", "b.test:3478"), ("a.test:3478", "A.TEST.:3478"),
            ("a.test:3478", "a.test:0"), ("a.test:3478", "host@bad:3478"),
            ("a.test", "b.test:3478"), ("a.test:3478", "224.0.0.1:3478"),
            ("a.test:3478", "[::1]:3478"), ("a.test:3478", ""),
        ] {
            let settings = Settings { stun: first.into(), secondary: Some(second.into()), ..Default::default() };
            assert!(settings.validate_pair().is_err());
        }
        let [a,b,c] = ["192.0.2.1:3478", "192.0.2.2:3478", "192.0.2.1:3479"]
            .map(|value| value.parse().unwrap());
        assert!(service_pairs(&[a], &[a], true).is_empty());
        assert_eq!(service_pairs(&[a], &[a,b,c], false), [(a, Some(b))]);
        assert_eq!(service_pairs(&[a], &[b,c], true), [(a, Some(b)), (a, Some(c))]);
        assert_eq!(service_pairs(&[a,b,c], &[a,b,c], true), [(a, Some(b)), (b, Some(c)), (c, Some(a))]);
    }

    #[test]
    fn xtcp_stun_dns_candidate_budget_and_order() {
        let addresses = || ["[::1]:3478", "0.0.0.0:3478", "224.0.0.1:3478", "127.0.0.1:3478",
            "127.0.0.1:3478", "127.0.0.2:3478", "127.0.0.3:3478", "127.0.0.4:3478"]
            .into_iter().map(|addr| addr.parse().unwrap()).collect();
        assert_eq!(primary_servers(addresses(), false), ["127.0.0.1:3478".parse::<SocketAddrV4>().unwrap()]);
        assert_eq!(primary_servers(addresses(), true), ["127.0.0.1:3478", "127.0.0.2:3478", "127.0.0.3:3478"]
            .map(|ip| ip.parse::<SocketAddrV4>().unwrap()));
    }

    #[test]
    fn xtcp_local_candidates_keep_the_route_deduplicate_and_cap() {
        let route = Ipv4Addr::new(192,168,10,1);
        let mask = Some(Ipv4Addr::new(255,255,255,0));
        let excluded = [Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(169,254,2,1), Ipv4Addr::new(224,0,0,1)];
        let list = excluded.into_iter().chain((1..=14).flat_map(|n| [Ipv4Addr::new(10,0,n,1); 2]))
            .chain([route]).map(|a| (a, mask));
        let selected = local_networks(route, list);
        assert_eq!(selected.len(), MAX_ASSISTED);
        assert_eq!(selected[0].addr(), route);
        assert_eq!(selected[0].prefix_len(), 24);
        assert_eq!(selected[9].addr(), Ipv4Addr::new(10,0,9,1));
        assert_eq!(local_networks(route, std::iter::empty())[0].prefix_len(), 32);
    }

    #[test]
    fn xtcp_nat_cli_skips_global_values_and_classifies_regular_boundaries() {
        let index = |args: &[&str]| command_index(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(index(&["-c","nat"]), None);
        assert_eq!(index(&["--mode=frp","--config","c.toml","nathole","discover"]), Some(3));
        assert_eq!(index(&["st","nat"]), None);
        let a = "192.0.2.1:5000".parse::<SocketAddrV4>().unwrap();
        for delta in [0,1,5,6,250] {
            let mapping = Mapping::from_pair([a, SocketAddrV4::new(*a.ip(), a.port() - delta)]);
            assert_eq!(mapping.ports_difference, delta);
            assert_eq!(mapping.regular_ports_change, matches!(delta, 1 | 5));
        }
    }

    #[test]
    fn xtcp_mapping_observations_match_frp_categories() {
        let a = "192.0.2.1:5000".parse().unwrap();
        for (b, expected) in [
            ("192.0.2.1:5000", ("EasyNAT", "BehaviorNoChange")),
            ("192.0.2.1:5001", ("HardNAT", "BehaviorPortChanged")),
            ("192.0.2.2:5000", ("HardNAT", "BehaviorIPChanged")),
            ("192.0.2.2:5001", ("HardNAT", "BehaviorBothChanged")),
        ] {
            assert_eq!(classify(a, b.parse().unwrap()), expected);
        }
    }

    #[test]
    fn xtcp_stun_decoder_rejects_short_attributes_and_incomplete_padding() {
        let mut packet = vec![0; 24];
        packet[..4].copy_from_slice(&[1, 1, 0, 4]);
        packet[20..].copy_from_slice(&[0, 1, 0, 8]);
        assert!(decode(&packet, true).is_err());
        packet.push(0);
        assert!(decode(&packet, true).is_err());
    }
}

fn classify(a: SocketAddrV4, b: SocketAddrV4) -> (&'static str, &'static str) {
    match (a.ip() != b.ip(), a.port() != b.port()) {
        (false, false) => ("EasyNAT", "BehaviorNoChange"),
        (false, true) => ("HardNAT", "BehaviorPortChanged"),
        (true, false) => ("HardNAT", "BehaviorIPChanged"),
        (true, true) => ("HardNAT", "BehaviorBothChanged"),
    }
}

// Derived only from the two bindings on one socket. Extra listeners have a
// different local port and must not change the reported mapping behavior.
#[derive(Clone, Copy, serde::Serialize)]
pub(crate) struct Mapping {
    nat_type: &'static str,
    behavior: &'static str,
    ports_difference: u16,
    regular_ports_change: bool,
}

impl Mapping {
    pub(crate) fn from_pair([first, second]: [SocketAddrV4; 2]) -> Self {
        let (nat_type, behavior) = classify(first, second);
        let ports_difference = if first.ip() == second.ip() {
            first.port().abs_diff(second.port())
        } else { 0 };
        Self { nat_type, behavior, ports_difference, regular_ports_change: (1..=5).contains(&ports_difference) }
    }
}

#[derive(Clone, Copy, serde::Serialize)]
pub(crate) struct Observation {
    pub revision: u64,
    pub attempt: u64,
    #[serde(flatten)]
    pub mapping: Mapping,
    pub stun: Stats,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct Settings {
    #[serde(rename = "natHoleStunServer", default)]
    pub stun: String,
    #[serde(rename = "rfrpStunSecondary", default)]
    pub secondary: Option<String>,
    #[serde(rename = "dnsServer", default)]
    pub dns: crate::dns::Resolver,
    #[serde(rename = "rfrpStunRetry", default)]
    pub retry: bool,
}

// Expose no DNS names, STUN endpoints or observed address pairs in the
// running client's status. The standalone discovery command is explicit.
#[derive(Clone, Copy, Default, serde::Serialize)]
pub(crate) struct Policy {
    pub revision: u64,
    secondary: bool,
    retry: bool,
}

// Global options may precede the Cobra subcommand. Skip their operands so a
// file named "nat" never changes how an ordinary startup command is parsed.
#[cfg(any(feature = "standalone", test))]
pub(crate) fn command_index(args: &[String]) -> Option<usize> {
    let mut scan = args.iter().enumerate();
    while let Some((index, arg)) = scan.next() {
        match arg.as_str() {
            "nat" | "nathole" => return Some(index),
            "-c" | "--config" | "--mode" => { scan.next()?; }
            _ if arg.starts_with("--config=") || arg.starts_with("-c=") || arg.starts_with("--mode=") => {}
            _ => return None,
        }
    }
    None
}

#[cfg(feature = "standalone")]
pub async fn command(args: &[String], index: usize, strict: bool) -> Result<()> {
    use anyhow::bail;
    use serde_json::json;
    use std::path::Path;
    if args.len() == index + 1 {
        println!("{HELP}");
        return Ok(());
    }
    let mut args = args[..index].iter().chain(&args[index + 1..]).map(String::as_str);
    // Official frpc accepts persistent flags on either side of discover.
    let mut discover = false;
    let (mut stun, mut secondary, mut config, mut local) = (None, None, None, None);
    let mut retry = None;
    let mut mode = None;
    let mut as_json = false;
    while let Some(arg) = args.next() {
        let (flag, inline) = arg.split_once('=').map_or((arg, None), |(name, value)| (name, Some(value)));
        let mut value = || inline.or_else(|| args.next()).filter(|s| !s.is_empty()).context("missing option value");
        match flag {
            "discover" if inline.is_none() && !discover => discover = true,
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "-j" | "--json" if inline.is_none() => as_json = true,
            "--stun" | "--nat_hole_stun_server" | "--nat-hole-stun-server" => stun = Some(value()?),
            "-s" | "--stun-secondary" => secondary = Some(value()?),
            "-l" | "--bind" | "--nat_hole_local_addr" | "--nat-hole-local-addr" => local = Some(value()?),
            "-c" | "--config" => {
                ensure!(config.is_none(), "duplicate --config");
                config = Some(value()?);
            }
            "--mode" => {
                ensure!(mode.is_none(), "duplicate --mode");
                mode = Some(value()?);
                ensure!(mode == Some("frp"), "NAT discovery requires frp mode");
            }
            "--stun-retry" => retry = Some(inline.unwrap_or("true").parse::<bool>()
                .context("--stun-retry requires true or false")?),
            _ => bail!("unknown option {arg}. Try 'rfrpc help nat discover'"),
        }
    }
    ensure!(discover, "missing discover command. Try 'rfrpc help nat discover'");
    let mut configured = config
        .map(|p| rfrp_config::compat::read_root::<Settings>(Path::new(p), rfrp_config::compat::Role::Client, strict))
        .transpose()?.unwrap_or_default();
    if let Some(host) = stun { configured.stun = host.to_owned(); }
    if let Some(host) = secondary { configured.secondary = Some(host.to_owned()); }
    if let Some(enabled) = retry { configured.retry = enabled; }
    let host = configured.server();
    configured.validate_pair()?;
    let addr = configured.local_address(local.unwrap_or(":0")).await?;
    let mut stats = Stats::default();
    let Discovery { socket, mapped: [first, second], .. } =
        configured.discover(addr, false, &mut stats).await?;
    let Mapping { nat_type: nat, behavior, ports_difference: difference, regular_ports_change: regular } =
        Mapping::from_pair([first, second]);
    let local = socket.local_addr()?;
    let local_ips = interfaces(Ipv4Addr::UNSPECIFIED).await;
    let public = local_ips.iter().any(|net| net.addr() == *first.ip() || net.addr() == *second.ip());
    if as_json {
        let mut result = json!({"stun_server":host, "nat_type":nat, "behavior":behavior, "local_addr":local,
            "mapped_addrs":[first, second], "public_network":public, "ports_difference":difference,
            "regular_ports_change":regular, "stun":stats});
        if let Some(second) = &configured.secondary { result["stun_secondary"] = json!(second); }
        println!("{result}");
    } else {
        println!("STUN server: {host}\nNAT type: {nat}\nBehavior: {behavior}\nMapped addresses: {first} {second}\nLocal address: {local}");
        println!("Public Network: {public}\nPort difference: {difference}\nRegular port change: {regular}");
        println!("STUN servers tried: {}\nRequests: {}\nRetransmissions: {}", stats.servers_tried, stats.requests, stats.retransmissions);
        if let Some(second) = &configured.secondary {
            println!("Secondary STUN server: {second}\nConfigured pairs tried: {}", stats.configured_pairs_tried.unwrap_or(0));
        }
    }
    Ok(())
}

pub(crate) struct Discovery {
    pub socket: UdpSocket,
    pub mapped: [SocketAddrV4; 2],
    pub local: Vec<Ipv4Net>,
    server: SocketAddrV4,
    alternate: SocketAddrV4,
    pub confirmed_third: Option<SocketAddrV4>,
    pub extra: Vec<Extra>,
}

pub(crate) struct Extra {
    pub socket: UdpSocket,
    pub mapped: SocketAddrV4,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

pub(crate) const EXTRA_LIMIT: usize = frp_wire::xtcp::EXTRA_LISTENERS;
static EXTRA_SOCKETS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);

impl Discovery {
    // Reuse the exact UDP socket. A locally configured third server may
    // neither replace the first pair nor supply another alternate address.
    pub async fn confirm_step(&mut self, third: SocketAddrV4, stats: &mut Stats) {
        let [a, b] = self.mapped;
        stats.step_check = Some("ineligible");
        let Some(expected) = next_mapping(a, b) else { return };
        if next_mapping(b, expected).is_none() { return; }
        if third == self.server || third == self.alternate {
            stats.step_check = Some("duplicate_server");
            return;
        }
        let attempt = binding(&self.socket, third, false, false, stats);
        let Ok(Ok(reply)) = timeout(Duration::from_millis(750), attempt).await else {
            stats.step_check = Some("unavailable");
            return;
        };
        if reply.mapped == expected {
            self.confirmed_third = Some(reply.mapped);
            stats.step_check = Some("matched");
        } else {
            stats.step_check = Some("mismatch");
        }
    }

    // Keep the first two measurements intact. Extra sockets still use the
    // original STUN server and may not introduce another egress address.
    pub async fn additional_bindings(&mut self, stats: &mut Stats) {
        use futures::{stream::FuturesUnordered, StreamExt};
        let [first, last] = self.mapped;
        if !frp_wire::xtcp::irregular(first, last) || !frp_wire::xtcp::valid_listener_set(&self.mapped) {
            return;
        }
        let Ok(local) = self.socket.local_addr() else { return };
        let server = self.server;
        let mut requests = FuturesUnordered::new();
        for _ in 0..EXTRA_LIMIT {
            let Ok(permit) = EXTRA_SOCKETS.try_acquire() else { break };
            let Ok(socket) = UdpSocket::bind((local.ip(), 0)).await else { break };
            stats.requests += 1;
            requests.push(async move {
                let mapped = binding(&socket, server, false, false, &mut Stats::default()).await.ok()?.mapped;
                Some(Extra { socket, mapped, _permit: permit })
            });
        }
        let deadline = Instant::now() + Duration::from_millis(750);
        while let Ok(Some(result)) = timeout_at(deadline, requests.next()).await {
            let Some(extra) = result else { continue };
            if (extra.mapped.ip() == first.ip() || extra.mapped.ip() == last.ip()) && usable(extra.mapped)
                && !self.mapped.contains(&extra.mapped)
                && !self.extra.iter().any(|item| item.mapped == extra.mapped) {
                self.extra.push(extra);
            }
        }
    }
}

const MAX_ASSISTED: usize = 10;

fn local_networks(route: Ipv4Addr, interfaces: impl Iterator<Item = (Ipv4Addr, Option<Ipv4Addr>)>) -> Vec<Ipv4Net> {
    let eligible = |ip: Ipv4Addr| usable(SocketAddrV4::new(ip, 1)) && !ip.is_loopback() && !ip.is_link_local();
    let mut addresses = Vec::new();
    // Prefer the route to STUN even when the host has more than ten addresses.
    if eligible(route) { addresses.push(Ipv4Net::from(route)); }
    for (ip, mask) in interfaces {
        if !eligible(ip) { continue; }
        let net = mask.and_then(|m| Ipv4Net::with_netmask(ip, m).ok())
            .filter(|net| net.prefix_len() > 0).unwrap_or_else(|| Ipv4Net::from(ip));
        if ip == route {
            addresses[0] = net;
        } else if addresses.len() < MAX_ASSISTED && !addresses.iter().any(|a| a.addr() == ip) {
            addresses.push(net);
        }
    }
    addresses
}

async fn interfaces(route: Ipv4Addr) -> Vec<Ipv4Net> {
    // Interface enumeration may block on some platforms. Failure must not
    // prevent the existing single-interface STUN path from working.
    let lookup = tokio::task::spawn_blocking(move || {
        use getifaddrs::InterfaceFlags;
        let adapters = getifaddrs::getifaddrs().ok()?;
        Some(local_networks(route, adapters.filter_map(|nic| {
            if !nic.flags.contains(InterfaceFlags::UP) || nic.flags.contains(InterfaceFlags::LOOPBACK) {
                return None;
            }
            let IpAddr::V4(ip) = nic.address.ip_addr()? else { return None };
            let mask = match nic.address.netmask() { Some(IpAddr::V4(m)) => Some(m), _ => None };
            Some((ip, mask))
        })))
    });
    match timeout(Duration::from_millis(500), lookup).await {
        Ok(Ok(Some(addresses))) => addresses,
        _ => local_networks(route, std::iter::empty()),
    }
}

fn primary_servers(addresses: Vec<SocketAddr>, retry: bool) -> Vec<SocketAddrV4> {
    let mut servers = Vec::new();
    for addr in addresses {
        let SocketAddr::V4(ip) = addr else { continue };
        if !usable(ip) || servers.contains(&ip) { continue; }
        servers.push(ip);
        if !retry || servers.len() == MAX_SERVERS { break; }
    }
    servers
}

fn split_service(value: &str) -> Result<(&str, u16)> {
    let (host, port) = value.rsplit_once(':').context("expected STUN host:port")?;
    let port = port.parse::<u16>().context("invalid STUN port")?;
    ensure!(!host.is_empty() && port != 0, "invalid STUN server");
    Ok((host, port))
}

fn validate_service(value: &str) -> Result<(&str, u16)> {
    let (host, port) = split_service(value)?;
    let valid = match host.parse::<Ipv4Addr>() {
        Ok(ip) => usable(SocketAddrV4::new(ip, port)),
        Err(_) => tokio_rustls::rustls::pki_types::DnsName::try_from(host).is_ok(),
    };
    ensure!(valid, "expected a unicast IPv4 address or DNS name for STUN");
    Ok((host, port))
}

type Pair = (SocketAddrV4, Option<SocketAddrV4>);

fn service_pairs(primary: &[SocketAddrV4], secondary: &[SocketAddrV4], retry: bool) -> Vec<Pair> {
    // Prefer a new primary and a new secondary on each retry. Overlapping
    // DNS answers must never produce two observations of the same endpoint.
    let mut pairs = Vec::new();
    for offset in 0..secondary.len() {
        for (i, &first) in primary.iter().enumerate() {
            let second = secondary[(i + offset) % secondary.len()];
            if first == second { continue; }
            pairs.push((first, Some(second)));
            if !retry || pairs.len() == MAX_SERVERS { return pairs; }
        }
    }
    pairs
}

impl Settings {
    pub(crate) fn policy(&self, revision: u64) -> Policy {
        Policy { revision, secondary: self.secondary.is_some(), retry: self.retry }
    }

    pub(crate) fn same_policy(&self, other: &Self) -> bool {
        self.server() == other.server() && self.secondary == other.secondary && self.retry == other.retry
            && self.dns.same_server(&other.dns)
    }

    fn server(&self) -> &str {
        if self.stun.is_empty() { DEFAULT_STUN } else { &self.stun }
    }

    pub(crate) fn validate_pair(&self) -> Result<()> {
        if self.stun.is_empty() {
            ensure!(self.secondary.is_none(), "rfrpStunSecondary requires explicit natHoleStunServer or --stun");
            return Ok(());
        }
        let (host, port) = validate_service(&self.stun).context("invalid natHoleStunServer")?;
        let Some(other) = &self.secondary else { return Ok(()) };
        let (second, second_port) = validate_service(other).context("invalid rfrpStunSecondary")?;
        ensure!(port != second_port || !host.trim_end_matches('.').eq_ignore_ascii_case(second.trim_end_matches('.')),
                "rfrpStunSecondary must be distinct from natHoleStunServer");
        Ok(())
    }

    #[cfg(feature = "standalone")]
    async fn local_address(&self, addr: &str) -> Result<SocketAddrV4> {
        let (host, port) = addr.rsplit_once(':').context("expected local IPv4 address or hostname and port")?;
        let port = port.parse::<u16>().context("invalid local UDP port")?;
        if host.is_empty() { return Ok(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)); }
        ensure!(host.parse::<Ipv4Addr>().is_ok() || tokio_rustls::rustls::pki_types::DnsName::try_from(host).is_ok(),
                "expected local IPv4 address or hostname");
        let addresses = timeout(TIMEOUT, self.dns.lookup(host, port)).await.context("local DNS lookup timed out")??;
        addresses.into_iter().find_map(|a| match a {
            SocketAddr::V4(v4) => Some(v4),
            _ => None,
        }).context("no local IPv4 address found")
    }

    async fn resolve(&self, value: &str, multiple: bool) -> Result<Vec<SocketAddrV4>> {
        let (host, port) = split_service(value)?;
        let addresses = timeout(TIMEOUT, self.dns.lookup(host, port))
            .await.context("STUN DNS lookup timed out")??;
        let servers = primary_servers(addresses, multiple);
        ensure!(!servers.is_empty(), "STUN server has no usable IPv4 address");
        Ok(servers)
    }

    pub(crate) async fn discover(&self, addr: SocketAddrV4, assisted: bool, stats: &mut Stats) -> Result<Discovery> {
        let deadline = Instant::now() + DISCOVERY_LIMIT;
        let pairs = if let Some(secondary) = &self.secondary {
            stats.configured_pairs_tried = Some(0);
            let (primary, other) = tokio::try_join!(self.resolve(self.server(), true), self.resolve(secondary, true))?;
            let pairs = service_pairs(&primary, &other, self.retry);
            ensure!(!pairs.is_empty(), "STUN servers must resolve to distinct IPv4 endpoints");
            pairs
        } else {
            self.resolve(self.server(), self.retry).await?.into_iter().map(|a| (a, None)).collect()
        };
        let mut last = None;
        for (i, &(server, secondary)) in pairs.iter().enumerate() {
            let now = Instant::now();
            if self.retry && now >= deadline { break; }
            if !pairs[..i].iter().any(|p| p.0 == server) { stats.servers_tried += 1; }
            if let Some(count) = &mut stats.configured_pairs_tried { *count += 1; }
            let attempt = observe(server, secondary, addr, assisted, self.retry, stats);
            // Never combine observations from different primaries. Each
            // retry candidate owns its socket until both bindings succeed.
            if !self.retry { return attempt.await; }
            let budget = (deadline - now) / (pairs.len() - i) as u32;
            match timeout_at(now + budget, attempt).await {
                Ok(Ok(observed)) => return Ok(observed),
                Ok(Err(error)) => last = Some(error),
                Err(_) => last = Some(anyhow::anyhow!("STUN address attempt timed out")),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("STUN discovery timed out")))
    }
}

async fn observe(server: SocketAddrV4, secondary: Option<SocketAddrV4>, mut addr: SocketAddrV4, assisted: bool, retry: bool,
                 stats: &mut Stats) -> Result<Discovery> {
    if addr.ip().is_unspecified() {
        let route = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        route.connect(server).await?;
        if let SocketAddr::V4(outbound) = route.local_addr()? {
            addr.set_ip(*outbound.ip());
        }
    }
    let local = if assisted && !addr.ip().is_loopback() {
        interfaces(*addr.ip()).await
    } else { Vec::new() };
    // Advertise one port on all eligible addresses only if the same socket
    // can actually receive there. Keep explicit CLI bindings unchanged.
    if local.len() > 1 { addr.set_ip(Ipv4Addr::UNSPECIFIED); }
    let socket = UdpSocket::bind(addr).await?;
    let first = binding(&socket, server, retry, secondary.is_none(), stats).await?;
    let alternate = secondary.or(first.alternate).filter(|addr| *addr != server).context(
        "STUN server needs a distinct OTHER-ADDRESS or CHANGED-ADDRESS for a second observation",
    )?;
    let second = binding(&socket, alternate, retry, secondary.is_none(), stats).await?;
    Ok(Discovery { socket, mapped: [first.mapped, second.mapped], local, server, alternate,
                   confirmed_third: None, extra: vec![] })
}

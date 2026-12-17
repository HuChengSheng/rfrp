//! Parse once at admission. DNS resolution belongs to each actual work
//! connection, after successful visitor TLS negotiation.
use anyhow::{ensure, Context, Result};
use std::net::Ipv6Addr;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub fn parse(value: &str) -> Result<Self> {
        let (host, service) = value
            .rsplit_once(':')
            .context("tls2raw localAddr requires host:port")?;
        ensure!(
            !host.chars().any(|ch| ch.is_control() || ch.is_whitespace())
                && !host.contains(['/', '\\', '?', '#', '@']),
            "invalid tls2raw localAddr host"
        );
        let host = if host.is_empty() {
            "127.0.0.1"
        } else if let Some(bracketed) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            let address = if let Some((ip, scope)) = bracketed.split_once('%') {
                ensure!(
                    !scope.is_empty() && !scope.contains(['%', ':', '[', ']']),
                    "invalid tls2raw IPv6 scope"
                );
                ip
            } else {
                bracketed
            };
            ensure!(
                address.parse::<Ipv6Addr>().is_ok(),
                "invalid tls2raw IPv6 address"
            );
            bracketed
        } else {
            ensure!(
                !host.contains([':', '[', ']', '%']),
                "tls2raw localAddr requires bracketed IPv6"
            );
            host
        };
        let port = service
            .parse::<u16>()
            .ok()
            .or_else(|| tcp_service(service))
            .filter(|&port| port != 0)
            .context("invalid tls2raw localAddr TCP port or service")?;
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }
}

// The portable TCP names in the reference Go resolver. Never consult an
// untrusted DNS resolver or make a connection while parsing configuration.
fn tcp_service(service: &str) -> Option<u16> {
    if service.len() > 64
        || !service
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        || !service
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let name = service.to_ascii_lowercase();
    let port = match name.as_str() {
        "ftp" => 21,
        "ssh" => 22,
        "telnet" => 23,
        "smtp" => 25,
        "gopher" => 70,
        "http" => 80,
        "pop3" => 110,
        "imap2" => 143,
        "imap3" => 220,
        "https" => 443,
        "submissions" => 465,
        "ftps" => 990,
        "imaps" => 993,
        "pop3s" => 995,
        _ => return system_service(&name),
    };
    Some(port)
}

fn system_service(name: &str) -> Option<u16> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static SERVICES: OnceLock<HashMap<String, u16>> = OnceLock::new();
    SERVICES
        .get_or_init(|| {
            let mut services = HashMap::new();
            #[cfg(windows)]
            let path = std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .map(|root| root.join(r"System32\drivers\etc\services"));
            #[cfg(not(windows))]
            let path = Some(std::path::PathBuf::from("/etc/services"));
            if let Some(text) = path.and_then(|p| std::fs::read_to_string(p).ok()) {
                for line in text.lines() {
                    let mut parts = line
                        .split('#')
                        .next()
                        .unwrap_or_default()
                        .split_ascii_whitespace();
                    let Some(service) = parts.next() else {
                        continue;
                    };
                    let Some(port) = parts
                        .next()
                        .and_then(|p| p.strip_suffix("/tcp"))
                        .and_then(|p| p.parse().ok())
                    else {
                        continue;
                    };
                    for alias in std::iter::once(service).chain(parts) {
                        services.entry(alias.to_ascii_lowercase()).or_insert(port);
                    }
                }
            }
            services
        })
        .get(name)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls2raw_accepts_endpoint_forms_without_resolving_names() {
        for (value, host, port) in [
            ("nas.example.invalid:65535", "nas.example.invalid", 65535),
            (":8080", "127.0.0.1", 8080),
            ("[::1]:443", "::1", 443),
            ("[fe80::1%eth0]:80", "fe80::1%eth0", 80),
            ("127.0.0.1:HTTP", "127.0.0.1", 80),
            ("localhost:https", "localhost", 443),
        ] {
            let endpoint = Endpoint::parse(value).unwrap();
            assert_eq!((endpoint.host.as_str(), endpoint.port), (host, port));
        }
    }

    #[test]
    fn tls2raw_rejects_bad_addresses_before_publication() {
        for value in [
            "",
            "host",
            "host:",
            "host:0",
            "host:65536",
            "host:-1",
            "site :90",
            "bad/name:77",
            "http://localhost:9",
            "localhost:4/path",
            "::1:70",
            "[::1:88",
            "[::1%]:88",
            "[::1%1%2]:88",
            "host\0:80",
            "host:unknown-rfrp-service",
        ] {
            assert!(Endpoint::parse(value).is_err(), "{value:?}");
        }
    }
}

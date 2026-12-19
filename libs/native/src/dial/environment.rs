//! Select a single outbound proxy at startup. Match exclusions against the
//! configured gateway only, without resolving it or consulting target names.
use super::{
    endpoint, invalid, proxy_tls, valid_password, valid_user, Hop, Kind, Protocol, Source,
};
use crate::config::Encryption;
use anyhow::Result;
use percent_encoding::percent_decode_str;
use std::{env, net::IpAddr};
use zeroize::Zeroizing;

const FIELD: &str = "transport.proxy_from_env";

fn read(key: &str) -> Result<Option<Zeroizing<String>>> {
    for name in [key, &key.to_ascii_uppercase()] {
        match env::var(name) {
            Ok(raw) if raw.is_empty() => continue,
            Ok(raw) => {
                let value = Zeroizing::new(raw);
                if value.len() > 8192 || value.chars().any(char::is_control) {
                    return Err(invalid(
                        FIELD,
                        "use single-line proxy environment values up to 8192 bytes",
                    ));
                }
                return Ok(Some(value));
            }
            Err(env::VarError::NotPresent) => continue,
            Err(_) => return Err(invalid(FIELD, "proxy environment variables must be UTF-8")),
        }
    }
    Ok(None)
}

pub(super) fn select(
    host: &str,
    port: u16,
    protocol: Protocol,
    encryption: Encryption,
) -> Result<(Source, Option<Hop>)> {
    let secure = protocol != Protocol::WebSocket && encryption == Encryption::Required;
    let keys = if secure {
        ["https_proxy", "http_proxy", "all_proxy"]
    } else {
        ["http_proxy", "https_proxy", "all_proxy"]
    };
    for key in keys {
        let Some(raw) = read(key)? else { continue };
        if read("no_proxy")?.is_some_and(|list| bypass(&list, host, port)) {
            return Ok((Source::Bypass, None));
        }
        // The parser may see secrets. Never attach its inputs or error chain.
        let mut hop = parse(&raw).ok_or_else(|| invalid(FIELD, match key {
            "https_proxy" => "invalid https_proxy/HTTPS_PROXY. Use http://, https:// or socks5:// with host:port and optional encoded user:password",
            "http_proxy" => "invalid http_proxy/HTTP_PROXY. Use http://, https:// or socks5:// with host:port and optional encoded user:password",
            _ => "invalid all_proxy/ALL_PROXY. Use http://, https:// or socks5:// with host:port and optional encoded user:password",
        }))?;
        if hop.kind == Kind::Https {
            let (name, _) = endpoint(&hop.address)?;
            hop.tls = Some(proxy_tls(name, None).map_err(|_| invalid(FIELD,
                "cannot initialize HTTPS proxy trust. Check the system CA bundle or configure transport.proxy.ca_file explicitly"))?);
        }
        return Ok((Source::Environment, Some(hop)));
    }
    Ok((Source::Direct, None))
}

fn parse(raw: &str) -> Option<Hop> {
    let (scheme, rest) = raw.split_once("://")?;
    let kind = match scheme.to_ascii_lowercase().as_str() {
        "http" => Kind::Http,
        "https" => Kind::Https,
        "socks5" => Kind::Socks5,
        _ => return None,
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.contains(['/', '\\', '?', '#']) || authority.chars().any(char::is_whitespace) {
        return None;
    }
    let (user, password, address) = match authority.split_once('@') {
        None => (None, None, authority),
        Some((info, address)) => {
            let (user, password) = info.split_once(':')?;
            if info.split('%').skip(1).any(|s| {
                !s.as_bytes()
                    .get(..2)
                    .is_some_and(|p| p.iter().all(u8::is_ascii_hexdigit))
            }) {
                return None;
            }
            let user = percent_decode_str(user).decode_utf8().ok()?.into_owned();
            let password = Zeroizing::new(percent_decode_str(password).collect::<Vec<_>>());
            if !valid_user(kind, &user) || !valid_password(&password) {
                return None;
            }
            (Some(user), Some(password), address)
        }
    };
    endpoint(address).ok()?;
    Some(Hop {
        kind,
        address: address.into(),
        user,
        password,
        tls: None,
    })
}

fn bypass(list: &str, host: &str, port: u16) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let ip = host.parse::<IpAddr>().ok();
    list.split(',').map(str::trim).any(|rule| {
        if rule == "*" {
            return true;
        }
        if let Ok(network) = rule.parse::<ipnet::IpNet>() {
            return ip.is_some_and(|ip| network.contains(&ip));
        }
        let name = if rule.parse::<IpAddr>().is_ok() {
            rule
        } else if let Some(name) = rule.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            name
        } else if let Some((name, value)) = rule.rsplit_once(':') {
            if value.parse::<u16>() != Ok(port) {
                return false;
            }
            name.strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(name)
        } else {
            rule
        };
        if let Some(ip) = ip {
            return name.parse::<IpAddr>() == Ok(ip);
        }
        let subdomains_only = name.starts_with("*.");
        let name = name
            .strip_prefix("*.")
            .or_else(|| name.strip_prefix('.'))
            .unwrap_or(name);
        let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
        !name.is_empty()
            && ((!subdomains_only && host == name)
                || host.strip_suffix(&name).is_some_and(|p| p.ends_with('.')))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions_match_the_gateway_only_at_host_boundaries() {
        let rules = "10.1.0.0/16, .Internal, [::1]:7443, ::2, *.lab.test:8443";
        for host in ["internal", "EDGE.internal.", "10.1.1.1", "::1", "::2"] {
            assert!(bypass(rules, host, 7443));
        }
        for host in [
            "notinternal",
            "internal.example",
            "10.2.1.1",
            "edge.lab.test",
        ] {
            assert!(!bypass(rules, host, 7443));
        }
        assert!(!bypass(rules, "::1", 80));
        assert!(!bypass("0.1", "127.0.0.1", 80));
        assert!(!bypass("localhost", "127.0.0.1", 80));
        assert!(bypass(rules, "edge.lab.test", 8443));
        assert!(!bypass(rules, "lab.test", 8443));
        assert!(bypass("*", "edge", 443));
    }

    #[test]
    fn proxy_authority_and_credentials_are_strict() {
        let hop = parse("SOCKS5://a%40b:p%3A%25%40@[::1]:1080/").unwrap();
        assert_eq!(hop.user.as_deref(), Some("a@b"));
        assert_eq!(hop.password.unwrap().as_slice(), b"p:%@");
        assert_eq!(hop.address, "[::1]:1080");
        for url in [
            "http://host",
            "http://host:0",
            "ntlm://host:80",
            "http://one:80/path",
            "http://a:b@c@host:80",
            "http://host:80#x",
            "http://host:80?x",
            "http://a:b%zz@host:80",
            "http://a:b%00@host:80",
            "http://a%3Ab:c@host:80",
            "http://:p@host:80",
            "http://a:@host:80",
            "http://a@host:80",
        ] {
            assert!(parse(url).is_none());
        }
    }
}

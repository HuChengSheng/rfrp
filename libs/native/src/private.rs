//! Private routes have no public socket. Both participants must authenticate
//! independently, even if they use the same gateway Connection Key.
use crate::config::{invalid, ClientConfig, Field, Hint, ServerConfig, ServiceKind};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, net::SocketAddr};

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Protocol {
    #[serde(rename = "ptcp")]
    Tcp,
    #[serde(rename = "pudp")]
    Udp,
    Vnet,
}

impl Protocol {
    pub fn kind(self) -> ServiceKind {
        match self {
            Self::Tcp => ServiceKind::Ptcp,
            Self::Udp => ServiceKind::Pudp,
            Self::Vnet => ServiceKind::Vnet,
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub provider: String,
    pub service: String,
    #[serde(rename = "type")]
    pub protocol: Protocol,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    #[serde(default)]
    pub direct: bool,
    #[serde(deserialize_with = "crate::config::env::scalar")]
    pub provider: String,
    #[serde(deserialize_with = "crate::config::env::scalar")]
    pub service: String,
    #[serde(rename = "type")]
    pub protocol: Protocol,
    pub allow: Vec<String>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Path {
    #[default]
    Relay,
    Auto,
    Direct,
}

impl Path {
    pub(crate) fn relay(&self) -> bool {
        *self == Self::Relay
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Access {
    pub(crate) path: Option<Path>,
    #[serde(deserialize_with = "crate::config::env::scalar")]
    pub provider: String,
    #[serde(deserialize_with = "crate::config::env::scalar")]
    pub service: String,
    #[serde(rename = "type")]
    pub protocol: Protocol,
    pub bind: Option<SocketAddr>,
    pub peer: Option<std::net::IpAddr>,
}

impl PartialEq for Access {
    fn eq(&self, other: &Self) -> bool {
        self.protocol == other.protocol
            && self.bind == other.bind
            && self.peer == other.peer
            && self.provider == other.provider
            && self.service == other.service
            && self.path() == other.path()
    }
}

impl Eq for Access {}

impl Access {
    // Resolve configuration defaults separately from the wire protocol.
    // Older access messages omit the path when requesting relay only.
    pub fn path(&self) -> Path {
        self.path.unwrap_or(match self.protocol {
            Protocol::Tcp | Protocol::Vnet => Path::Auto,
            Protocol::Udp => Path::Relay,
        })
    }

    pub fn target(&self) -> Target {
        Target {
            provider: self.provider.clone(),
            service: self.service.clone(),
            protocol: self.protocol,
        }
    }
}

fn valid(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

pub(crate) fn validate_server(cfg: &mut ServerConfig) -> Result<()> {
    if let Some([first, second]) = cfg.direct_ports {
        if first == second
            || [first, second].iter().any(|&port| port < 1024 || cfg.listener_ports().contains(&port))
        {
            return Err(anyhow::anyhow!("choose two distinct UDP ports from 1024–65535 outside the gateway, dashboard and metrics ports")
                .context(Field("direct_ports".into())));
        }
        // The last direct route may be disabled online while the two
        // observation sockets remain bound until the next gateway restart.
    }
    ensure!(
        cfg.private_services.len() <= 1024,
        "at most 1024 private services per gateway"
    );
    let mut pairs = HashSet::new();
    let enabled: HashSet<_> = cfg.auth.iter().flat_map(|a| a.accounts())
        .filter_map(|(name, a)| name.filter(|_| a.enabled()).map(str::to_owned)).collect();
    for (i, rule) in cfg.private_services.iter().enumerate() {
        let error = |key: &str, msg: &'static str| invalid(format!("private_services[{i}].{key}"), msg);
        let identified = |id: &str| {
            // Only authenticated named accounts can claim these identities.
            // A dangling ACL must not prevent emergency revocation.
            valid(id) && (cfg.auth.is_none() || crate::scram::valid_name(id))
        };
        if rule.protocol == Protocol::Vnet {
            if rule.allow.len() != 1 || rule.allow.contains(&rule.provider) {
                return Err(error("allow", "a vnet route requires exactly one other device. Use a separate named service per peer"));
            }
            if cfg.transport.encryption != crate::config::Encryption::Required {
                return Err(error(
                    "type",
                    "vnet requires TLS 1.3 on both endpoints and the gateway",
                ));
            }
        }
        if rule.provider.starts_with("ssh:") {
            if rule.direct {
                return Err(error("direct","OpenSSH -R cannot negotiate direct QUIC. Remove direct = true or use rfrpc as the provider"));
            }
            if cfg.ssh.is_none()
                || rule.protocol != Protocol::Tcp
                || cfg.transport.encryption != crate::config::Encryption::Required
            {
                return Err(error(
                    "provider",
                    "SSH private providers require [ssh], ptcp and TLS 1.3 to the access client",
                ));
            }
        } else if rule.direct
            && (!rule.protocol.kind().supports_direct()
                || cfg.direct_ports.is_none()
                || cfg.transport.encryption != crate::config::Encryption::Required)
        {
            return Err(error("direct","direct requires ptcp or vnet, TLS 1.3 and two top-level UDP observation ports, e.g. direct_ports = [7444, 7445]"));
        } else if !identified(&rule.provider) {
            return Err(error("provider","use a device grant name or a named account under [auth.users]"));
        }
        if !valid(&rule.service) || !pairs.insert((&rule.provider, &rule.service)) {
            return Err(error(
                "service",
                "use a nonempty service name unique to this provider, even across ptcp, pudp and vnet",
            ));
        }
        let mut names = HashSet::new();
        // An explicit empty list pauses PTCP/PUDP access, including SSH
        // services whose selector must keep its matching rule.
        if rule.allow.len() > 64
            || rule.allow.iter().any(|name| {
                !identified(name) || name.starts_with("ssh:") || name == "*" || !names.insert(name)
            })
        {
            return Err(error("allow","list up to 64 distinct named accounts or device grants without wildcards"));
        }
        if let Some(auth) = &mut cfg.auth {
            for (field, id) in std::iter::once(("provider", &rule.provider))
                .chain(rule.allow.iter().map(|id| ("allow", id))) {
                if auth.warnings.len() >= 32 { break; }
                if !id.starts_with("ssh:") && !enabled.contains(id) {
                    auth.warnings.push((format!("private_services[{i}].{field}"),
                        format!("account '{id}' is missing or disabled. Access remains inactive for that account")));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn check_identity(cfg: &ClientConfig) -> Result<()> {
    if cfg
        .auth
        .as_ref()
        .is_some_and(|auth| auth.name().is_none())
    {
        return Err(invalid("auth.name", "private access requires a named account. Set auth.name and use the account's credential"));
    }
    Ok(())
}

pub(crate) fn check_direct(cfg: &ClientConfig, supported: bool) -> Result<()> {
    ensure!(supported, Hint("direct paths require type = 'ptcp' or 'vnet'. For pudp use path = 'relay' or omit path"));
    ensure!(
        cfg.transport.encryption == crate::config::Encryption::Required,
        Hint("direct paths require TLS 1.3. Restore transport.encryption = 'required' on both peers")
    );
    ensure!(
        !cfg.dial.proxied(),
        Hint("direct UDP cannot use transport.proxy or an environment proxy. Keep relay mode with an outbound proxy")
    );
    Ok(())
}

pub(crate) fn validate_client(cfg: &ClientConfig) -> Result<()> {
    if cfg.services.iter().any(|s| s.kind.private()) {
        check_identity(cfg)?;
    }
    validate_access(cfg, &cfg.access)
}

pub(crate) fn validate_access(cfg: &ClientConfig, entries: &[Access]) -> Result<()> {
    if !entries.is_empty() {
        check_identity(cfg)?;
    }
    ensure!(
        entries.len() <= crate::session::MAX_SERVICES,
        "at most 64 private access listeners per client"
    );
    let mut addresses = HashSet::new();
    for (i, access) in entries.iter().enumerate() {
        let error = |key: &str, msg: &'static str| invalid(format!("access[{i}].{key}"), msg);
        if access.provider.starts_with("ssh:") {
            if cfg.transport.encryption != crate::config::Encryption::Required {
                return Err(error("provider", "SSH private access requires TLS 1.3 to the gateway. Restore the default transport.encryption"));
            }
            if access.protocol != Protocol::Tcp {
                return Err(error(
                    "type",
                    "SSH providers support only ptcp private services",
                ));
            }
            if access.path() == Path::Direct {
                return Err(error("path","OpenSSH -R connects only to the gateway and cannot negotiate direct QUIC. Use auto or relay, or run rfrpc on the provider for direct access"));
            }
        }
        if access.path() == Path::Direct
            || (access.protocol == Protocol::Udp && !access.path().relay())
        {
            check_direct(cfg, access.protocol.kind().supports_direct())
                .map_err(|e| e.context(Field(format!("access[{i}].path"))))?;
        }
        if !valid(&access.provider) {
            return Err(error(
                "provider",
                "set the provider's authenticated account or device grant name",
            ));
        }
        if !valid(&access.service) {
            return Err(error("service", "set the private service name"));
        }
        if access.protocol == Protocol::Vnet {
            if access.bind.is_some() {
                return Err(error(
                    "bind",
                    "vnet uses a virtual IP. Remove bind and configure peer",
                ));
            }
            continue;
        }
        if access.peer.is_some() {
            return Err(error("peer", "peer is only valid for vnet access"));
        }
        let bind = access.bind.ok_or_else(|| {
            error(
                "bind",
                "set bind to a loopback socket, e.g. 127.0.0.1:16000",
            )
        })?;
        if !bind.ip().is_loopback() || bind.port() == 0 {
            return Err(error(
                "bind",
                "use a loopback address and nonzero port, e.g. 127.0.0.1:16000 or [::1]:16000",
            ));
        }
        if !addresses.insert((access.protocol, bind)) {
            return Err(error("bind", "duplicate access listener. Choose a unique loopback socket per protocol"));
        }
    }
    Ok(())
}

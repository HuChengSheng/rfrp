//! SSH forwarding is a separate, opt-in ingress. A key cannot inherit any
//! native login grants, and an SSH username is never a native device name.
use super::{credential_path, Field, ServiceKind};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshConfig {
    pub listen: SocketAddr,
    pub host_key_file: PathBuf,
    pub users: Vec<SshGrant>,
    #[serde(skip)]
    reserved: HashSet<u16>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshGrant {
    pub name: String,
    pub public_key_file: PathBuf,
    #[serde(default = "loopback")]
    pub bind: IpAddr,
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Named service -> OpenSSH remote port. No OS listener for this number.
    #[serde(default)]
    pub services: BTreeMap<String, u16>,
    #[serde(skip)]
    destinations: BTreeMap<String, (ServiceKind, u16)>,
}

fn loopback() -> IpAddr {
    std::net::Ipv4Addr::LOCALHOST.into()
}

impl SshConfig {
    pub(super) fn prepare(
        &mut self,
        path: &Path,
        proxy: IpAddr,
        mut blocked: HashSet<u16>,
    ) -> Result<()> {
        let listen = self.listen.port();
        if listen == 0 || !blocked.insert(listen) || self.listen.ip().is_multicast() {
            return Err(anyhow::anyhow!("choose a nonzero SSH listener separate from control, web, metrics, discovery and shared routes")
                .context(Field("ssh.listen".into())));
        }
        self.host_key_file = credential_path(path, &self.host_key_file)
            .with_context(|| Field("ssh.host_key_file".into()))?;
        if !(1..=256).contains(&self.users.len()) {
            return Err(anyhow::anyhow!("configure 1 to 256 [[ssh.users]] entries")
                .context(Field("ssh.users".into())));
        }
        let mut names = HashSet::new();
        self.reserved.insert(listen);
        for (i, user) in self.users.iter_mut().enumerate() {
            let field = |key: &str| Field(format!("ssh.users[{i}].{key}"));
            if !crate::scram::valid_name(&user.name) || !names.insert(&user.name) {
                return Err(anyhow::anyhow!("choose a unique SSH username of 1–64 ASCII letters, digits, dots, hyphens or underscores")
                    .context(field("name")));
            }
            user.public_key_file = credential_path(path, &user.public_key_file)
                .with_context(|| field("public_key_file"))?;
            if user.bind.is_multicast() || (!user.bind.is_loopback() && user.bind != proxy) {
                return Err(anyhow::anyhow!(
                    "use a loopback IP or the exact gateway proxy_bind address for SSH forwards"
                )
                .context(field("bind")));
            }
            if !(1..=64).contains(&(user.ports.len() + user.services.len()))
                || user
                    .ports
                    .iter()
                    .any(|&p| p == 0 || blocked.contains(&p) || !self.reserved.insert(p))
            {
                return Err(anyhow::anyhow!("choose 1 to 64 ports and named services. TCP ports must be nonzero, distinct and separate from gateway listeners")
                    .context(field("ports")));
            }
            let mut selectors: HashSet<_> = user.ports.iter().copied().collect();
            for (service, &selector) in &user.services {
                if !super::valid_name(service)
                    || selector == 0
                    || !selectors.insert(selector)
                    || user
                        .ports
                        .iter()
                        .any(|p| service == &format!("ssh:{}-{p}", user.name))
                {
                    return Err(anyhow::anyhow!("use a unique service name and a nonzero SSH selector distinct from this user's other ports and services")
                        .context(field("services")));
                }
            }
        }
        Ok(())
    }

    pub(super) fn routes(
        &mut self,
        routes: &[crate::ingress::Rule],
        private: &[crate::private::Rule],
    ) -> Result<()> {
        let mut register = |owner: &str,
                            service: &str,
                            kind: ServiceKind,
                            port: u16,
                            field: String|
         -> Result<()> {
            let Some(name) = owner.strip_prefix("ssh:") else {
                return Ok(());
            };
            let user=self.users.iter_mut().find(|u|u.name==name && u.services.contains_key(service))
                .context("unknown SSH identity or service. Add the service name under [ssh.users.services]")
                .with_context(|| Field(field.clone()))?;
            if user
                .destinations
                .insert(service.to_owned(), (kind, port))
                .is_some_and(|previous| previous != (kind, port))
            {
                return Err(anyhow::anyhow!(
                    "one named SSH service can only serve one protocol and listener port"
                )
                .context(Field(field)));
            }
            Ok(())
        };
        for (index, rule) in routes.iter().enumerate() {
            for (i, (owner, name, kind, port)) in rule.destination_refs().enumerate() {
                let field = if i == 0 {
                    format!("routes[{index}].client")
                } else {
                    format!("routes[{index}].replicas[{}].client", i - 1)
                };
                register(owner, name, kind, port, field)?;
            }
        }
        for (index, rule) in private.iter().enumerate() {
            register(
                &rule.provider,
                &rule.service,
                rule.protocol.kind(),
                0,
                format!("private_services[{index}].provider"),
            )?;
        }
        for (i, user) in self.users.iter().enumerate() {
            if user.services.len() != user.destinations.len() {
                return Err(anyhow::anyhow!("each named SSH service needs a matching [[routes]] or [[private_services]] entry")
                    .context(Field(format!("ssh.users[{i}].services"))));
            }
        }
        Ok(())
    }

    pub(crate) fn reserves(&self, port: u16) -> bool {
        self.reserved.contains(&port)
    }
    pub(crate) fn reserved_ports(&self) -> impl Iterator<Item = u16> + '_ {
        self.reserved.iter().copied()
    }
}

impl SshGrant {
    pub(crate) fn destination(&self, selector: u16) -> Option<(&str, ServiceKind, u16)> {
        let (service, _) = self.services.iter().find(|(_, p)| **p == selector)?;
        let &(kind, port) = self.destinations.get(service)?;
        Some((service, kind, port))
    }
}

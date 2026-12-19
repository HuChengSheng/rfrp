//! An account snapshot. Every credential or effective port change creates
//! a new grant. Unrelated edits keep the old Arc and its live sessions.
use super::*;
use crate::token::{Auth, Ports};
use hmac::{Hmac, Mac};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum AccountId {
    Global,
    User(String),
}

impl AccountId {
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Global => None,
            Self::User(name) => Some(name),
        }
    }

    // Neither "admin" nor "shared" have any special meaning as usernames.
    pub(super) fn scram_name(&self) -> String {
        match self {
            Self::Global => "A".to_owned(),
            Self::User(name) => format!("U{name}"),
        }
    }

    pub(super) fn from_scram(value: &str) -> Option<Self> {
        match value {
            "A" => Some(Self::Global),
            _ => value
                .strip_prefix('U')
                .filter(|name| scram::valid_name(name))
                .map(|name| Self::User(name.to_owned())),
        }
    }
}

impl From<Option<&str>> for AccountId {
    fn from(name: Option<&str>) -> Self {
        name.map_or(Self::Global, |s| Self::User(s.to_owned()))
    }
}

pub(super) enum Credential {
    Token(scram::Verifier),
    Mtls([u8; 32]),
    Oidc(String),
}

struct User {
    method: &'static str,
    inherits: bool,
    ports: Arc<Ports>,
    delivery: Option<([u8; 32], String)>,
    active: Option<Active>,
}

struct Active {
    tag: [u8; 32],
    credential: Arc<Credential>,
    grant: Arc<Grant>,
}

pub(super) struct Accounts {
    entries: BTreeMap<AccountId, User>,
    key: Arc<zeroize::Zeroizing<[u8; 32]>>,
    ports: Arc<Ports>,
}

enum Input<'a> {
    Token(&'a str),
    Mtls([u8; 32]),
    Oidc(&'a str),
}

impl Input<'_> {
    fn tag(&self, key: &[u8]) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC key");
        let (kind, data): (u8, &[u8]) = match self {
            Input::Token(s) => (scram::TOKEN, s.as_bytes()),
            Input::Mtls(fp) => (MTLS, fp),
            Input::Oidc(s) => (OIDC, s.as_bytes()),
        };
        mac.update(&[kind]);
        mac.update(data);
        mac.finalize().into_bytes().into()
    }

    fn credential(self) -> Result<Credential> {
        Ok(match self {
            Self::Token(s) => Credential::Token(scram::Verifier::token(s)?),
            Self::Mtls(fp) => Credential::Mtls(fp),
            Self::Oidc(sub) => Credential::Oidc(sub.to_owned()),
        })
    }
}

impl Accounts {
    pub(super) fn compile(auth: &Auth, old: Option<&Self>) -> Result<Self> {
        let key = old
            .map(|prev| prev.key.clone())
            .unwrap_or_else(|| Arc::new(zeroize::Zeroizing::new(rand::random())));
        let ports = auth.policy()?;
        let mut entries = BTreeMap::new();
        for (name, account) in auth.accounts() {
            let method = match account.method() {
                "token" => "token",
                "mtls" => "mtls",
                "oidc" => "oidc",
                _ if !account.enabled() => "disabled",
                _ => anyhow::bail!("invalid account method"),
            };
            let input = if !account.enabled() {
                None
            } else {
                Some(match method {
                    "token" => Input::Token(account.secret()),
                    "mtls" => Input::Mtls(
                        account
                            .fingerprint()
                            .context("missing account fingerprint")?,
                    ),
                    "oidc" => Input::Oidc(account.subject().context("missing account subject")?),
                    _ => unreachable!(),
                })
            };
            let id = AccountId::from(name);
            let allowed = account.ports();
            let inherits = account.inherits();
            let delivery = account.delivery().filter(|_| account.enabled());
            let active = if let Some(input) = input {
                let tag = input.tag(key.as_slice());
                let previous = old
                    .and_then(|o| o.entries.get(&id))
                    .and_then(|u| u.active.as_ref())
                    .filter(|a| a.tag == tag);
                let credential = match previous {
                    Some(a) => a.credential.clone(),
                    None => Arc::new(input.credential()?),
                };
                let grant = match previous {
                    Some(a) if a.grant.allowed_ports() == allowed.as_ref() => a.grant.clone(),
                    _ => Arc::new(Grant::shared(allowed.clone())),
                };
                Some(Active {
                    tag,
                    credential,
                    grant,
                })
            } else {
                None
            };
            if let Some((previous, der)) = delivery {
                ensure!(
                    matches!(active.as_ref().map(|a| a.credential.as_ref()), Some(Credential::Mtls(fp)) if *fp != previous),
                    "invalid mTLS certificate delivery"
                );
                if let Some(old) = old {
                    let prior = old
                        .entries
                        .get(&id)
                        .context("a renewal requires an existing mTLS account")?;
                    let unchanged = prior
                        .delivery
                        .as_ref()
                        .is_some_and(|(fp, active_der)| *fp == previous && active_der == der);
                    let known = matches!(old.credential(&id), Some(Credential::Mtls(fp)) if *fp == previous);
                    ensure!(
                        unchanged || known,
                        "renewal requires the current certificate of this account"
                    );
                    ensure!(
                        unchanged || prior.ports == allowed,
                        "renew the account without changing ports"
                    );
                }
            }
            let user = User {
                method,
                inherits,
                ports: allowed,
                active,
                delivery: delivery.map(|(fp, der)| (fp, der.to_owned())),
            };
            ensure!(entries.insert(id, user).is_none(), "duplicate account");
        }
        Ok(Self {
            entries,
            key,
            ports,
        })
    }

    pub(super) fn credential(&self, id: &AccountId) -> Option<&Credential> {
        Some(&self.entries.get(id)?.active.as_ref()?.credential)
    }
}

impl Server {
    pub(crate) fn user_ids(&self) -> impl Iterator<Item = &AccountId> {
        self.users.entries.keys()
    }

    pub(crate) fn user_tag(&self, id: &AccountId) -> Option<[u8; 32]> {
        Some(self.users.entries.get(id)?.active.as_ref()?.tag)
    }

    pub(crate) fn user_method(&self, id: &AccountId) -> &'static str {
        self.users.entries.get(id).map_or("disabled", |u| u.method)
    }

    pub(crate) fn user_inherits(&self, id: &AccountId) -> bool {
        self.users.entries.get(id).is_some_and(|u| u.inherits)
    }

    pub(crate) fn user_ports(&self, id: &AccountId) -> &[u16] {
        self.users.entries.get(id).map_or(&[], |u| u.ports.as_ref())
    }

    pub(crate) fn global_ports(&self) -> &[u16] {
        &self.users.ports
    }

    pub(crate) fn grant(&self, id: &AccountId) -> Option<&Arc<Grant>> {
        Some(&self.users.entries.get(id)?.active.as_ref()?.grant)
    }

    pub(crate) fn delivery(&self, id: &AccountId) -> Option<([u8; 32], &str)> {
        let (fp, der) = self.users.entries.get(id)?.delivery.as_ref()?;
        Some((*fp, der.as_str()))
    }

    // Compare against the current snapshot, including previous hot reloads.
    // Report only schema keys, never credential values or paths.
    pub(crate) fn changed_account_field(&self, auth: &Auth) -> Option<String> {
        let Ok(next) = self.with_users(auth) else { return Some("auth".into()) };
        if self.users.ports != next.users.ports {
            return Some("auth.allow_ports".into());
        }
        for id in next.user_ids() {
            let field = || id.name().map_or_else(|| "auth".into(), |s| format!("auth.users.{s}"));
            if !self.users.entries.contains_key(id) {
                return Some(field());
            }
            if self.user_method(id) != next.user_method(id) {
                return Some(format!("{}.method", field()));
            }
            if self.user_inherits(id) != next.user_inherits(id)
                || self.user_ports(id) != next.user_ports(id) {
                return Some(format!("{}.allow_ports", field()));
            }
            if self.user_tag(id) != next.user_tag(id) || self.delivery(id) != next.delivery(id) {
                return Some(field());
            }
        }
        self.user_ids().find(|id| !next.users.entries.contains_key(id)).map(|id| {
            if id.name().is_some() { "auth.users".into() } else { "auth".into() }
        })
    }

    pub(crate) fn with_users(&self, auth: &Auth) -> Result<Self> {
        ensure!(
            !auth.has_oidc() || self.oidc.is_some(),
            "restart rfrps to enable OIDC"
        );
        ensure!(
            !auth.has_mtls() || self.client_ca_count() > 0,
            "restart rfrps to enable client TLS authentication"
        );
        Ok(Self {
            live: self.live.clone(),
            alpn: self.alpn,
            oidc: self.oidc.clone(),
            users: Arc::new(Accounts::compile(auth, Some(&self.users))?),
            require_cert: mtls_only(auth),
        })
    }
}

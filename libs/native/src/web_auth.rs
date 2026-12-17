//! Basic authentication shared by the two compatibility management listeners.
use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, SaltString},
    Argon2, PasswordHasher, PasswordVerifier,
};

pub fn hash_password(password: &str) -> Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
        .map(|v| v.to_string())
        .map_err(|_| anyhow::anyhow!("cannot generate admin password hash"))
}

pub fn validate_hash(text: &str) -> Result<()> {
    let hash =
        PasswordHash::new(text).map_err(|_| anyhow::anyhow!("invalid administrator hash"))?;
    ensure!(
        hash.algorithm.as_str() == "argon2id"
            && hash.version == Some(19)
            && hash.salt.is_some()
            && hash.hash.is_some()
            && hash
                .params
                .get_decimal("m")
                .is_some_and(|m| (19456..=65536).contains(&m))
            && hash
                .params
                .get_decimal("t")
                .is_some_and(|t| (2..=6).contains(&t))
            && hash
                .params
                .get_decimal("p")
                .is_some_and(|p| (1..=4).contains(&p)),
        "expected bounded Argon2id v19 administrator hash"
    );
    Ok(())
}
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use hyper::{header, HeaderMap};
use rfrp_proxy::Credentials;
use serde::Deserialize;

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Viewer {
    user: String,
    password: String,
}

impl Viewer {
    pub fn validate(&self, admin_user: &str, admin_password: &str) -> Result<()> {
        ensure!(
            !admin_user.trim().is_empty() && !admin_password.trim().is_empty(),
            "webServer.rfrpViewer requires an administrator username and password"
        );
        ensure!(
            !self.user.trim().is_empty()
                && !self.password.trim().is_empty()
                && !self.user.contains(':')
                && !self.user.chars().any(char::is_control),
            "invalid webServer.rfrpViewer credentials"
        );
        ensure!(
            self.user != admin_user && self.password != admin_password,
            "viewer and administrator must use different usernames and passwords"
        );
        Ok(())
    }
}

pub fn session_lifetime(minutes: Option<u32>) -> Result<std::time::Duration> {
    let minutes = minutes.unwrap_or(12 * 60);
    ensure!(
        (1..=10080).contains(&minutes),
        "web session lifetime must be 1 to 10080 minutes"
    );
    Ok(std::time::Duration::from_secs(u64::from(minutes) * 60))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Administrator,
    Viewer,
}

pub struct HashedAdmin {
    user: String,
    hash: String,
    // Only the successful credential fingerprint is cached, never Basic headers.
    cached: std::sync::Mutex<Option<(std::time::Instant, Credentials)>>,
    gate: std::sync::Arc<tokio::sync::Semaphore>,
}

impl HashedAdmin {
    pub fn new(user: &str, hash: &str) -> Result<Self> {
        validate_hash(hash)?;
        Ok(Self {
            user: user.into(),
            hash: hash.into(),
            cached: Default::default(),
            gate: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }
    pub async fn check(&self, headers: &HeaderMap) -> Option<Role> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let auth = values.next()?.to_str().ok()?;
        if auth.len() > 2048 || values.next().is_some() {
            return None;
        }
        let (scheme, value) = auth.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Basic") {
            return None;
        }
        let bytes = zeroize::Zeroizing::new(STANDARD.decode(value).ok()?);
        let (user, password) = std::str::from_utf8(&bytes).ok()?.split_once(':')?;
        self.verify(user, password).await
    }

    pub async fn verify(&self, user: &str, password: &str) -> Option<Role> {
        if user != self.user || password.is_empty() {
            return None;
        }
        if self.cached.lock().ok()?.as_ref().is_some_and(|(when, c)| {
            when.elapsed().as_secs() < 60 && c.matches(user.as_bytes(), password.as_bytes())
        }) {
            return Some(Role::Administrator);
        }
        let permit = self.gate.clone().try_acquire_owned().ok()?;
        let hash = self.hash.clone();
        let password = zeroize::Zeroizing::new(password.to_owned());
        let user = user.to_owned();
        let credential = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            Argon2::default()
                .verify_password(password.as_bytes(), &PasswordHash::new(&hash).ok()?)
                .ok()?;
            Credentials::configured(&user, &password)
        })
        .await
        .ok()??;
        *self.cached.lock().ok()? = Some((std::time::Instant::now(), credential));
        Some(Role::Administrator)
    }
}

pub struct Accounts {
    administrator: Credentials,
    viewer: Option<Credentials>,
}

impl Accounts {
    pub fn configured(user: &str, password: &str, viewer: Option<&Viewer>) -> Result<Option<Self>> {
        if let Some(v) = viewer {
            v.validate(user, password)?;
        }
        Ok(
            Credentials::configured(user, password).map(|administrator| Self {
                administrator,
                viewer: viewer.and_then(|v| Credentials::configured(&v.user, &v.password)),
            }),
        )
    }

    pub fn authenticate(&self, headers: &HeaderMap) -> Option<Role> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let auth = values.next()?.to_str().ok()?;
        if values.next().is_some() {
            return None;
        }
        let (scheme, token) = auth.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Basic") {
            return None;
        }
        let bytes = zeroize::Zeroizing::new(STANDARD.decode(token).ok()?);
        let p = bytes.iter().position(|b| *b == b':')?;
        self.verify(&bytes[..p], &bytes[p + 1..])
    }

    pub fn verify(&self, user: &[u8], password: &[u8]) -> Option<Role> {
        let matches = |c: &Credentials| c.matches(user, password);
        let admin = matches(&self.administrator);
        let viewer = self.viewer.as_ref().is_some_and(matches);
        match (admin, viewer) {
            (true, false) => Some(Role::Administrator),
            (false, true) => Some(Role::Viewer),
            _ => None,
        }
    }
}

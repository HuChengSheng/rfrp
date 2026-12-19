//! Native authentication of one multiplexed TLS tunnel. Subjects come from
//! verified access tokens. The gateway owns the mapping to rfrp identities.
use crate::config::{credential_path, invalid, Field};
use anyhow::{ensure, Context, Result};
use portable_atomic::{AtomicU64, Ordering};
use rfrp_config::compat::{read_token_file, AuthorizedExec, ExecPolicy, ExecSource};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

const MAX_TOKEN: usize = 12 * 1024;
// WSS uses HTTP/1.1 ALPN. Confirm the peer protocol before sending any bearer.
pub(crate) const PREFACE: &[u8; 12] = b"rfrp/oidc/1\n";

#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    issuer: String,
    audience: String,
    ca_file: Option<PathBuf>,
    token_endpoint: String,
    client_id: String,
    client_secret_file: Option<PathBuf>,
    scope: String,
    token_file: Option<PathBuf>,
    token_command: Option<Vec<String>>,
}

impl Settings {
    pub(crate) fn changed_field(&self, next: &Self) -> &'static str {
        [
            ("auth.oidc.issuer", self.issuer != next.issuer),
            ("auth.oidc.audience", self.audience != next.audience),
            ("auth.oidc.ca_file", self.ca_file != next.ca_file),
            ("auth.oidc.token_endpoint", self.token_endpoint != next.token_endpoint),
            ("auth.oidc.client_id", self.client_id != next.client_id),
            ("auth.oidc.client_secret_file", self.client_secret_file != next.client_secret_file),
            ("auth.oidc.scope", self.scope != next.scope),
            ("auth.oidc.token_file", self.token_file != next.token_file),
            ("auth.oidc.token_command", self.token_command != next.token_command),
        ].into_iter().find_map(|(field, changed)| changed.then_some(field)).unwrap_or("auth.oidc")
    }

    pub(crate) fn prepare(&mut self, path: &Path, server: bool, policy: ExecPolicy) -> Result<()> {
        for (name, item) in [
            ("ca_file", &mut self.ca_file),
            ("client_secret_file", &mut self.client_secret_file),
            ("token_file", &mut self.token_file),
        ] {
            if let Some(p) = item {
                *p =
                    credential_path(path, p).with_context(|| Field(format!("auth.oidc.{name}")))?;
            }
        }
        let direct = self.token_file.is_some() || self.token_command.is_some();
        let exchange = [
            (!self.token_endpoint.is_empty(), "auth.oidc.token_endpoint"),
            (!self.client_id.is_empty(), "auth.oidc.client_id"),
            (self.client_secret_file.is_some(), "auth.oidc.client_secret_file"),
            (!self.scope.is_empty(), "auth.oidc.scope"),
        ].into_iter().find_map(|(present, name)| present.then_some(name));
        if server {
            if let Some(field) = exchange
                .or(self.token_file.as_ref().map(|_| "auth.oidc.token_file"))
                .or(self.token_command.as_ref().map(|_| "auth.oidc.token_command")) {
                return Err(invalid(field, "OIDC credential sources belong on the client. Configure issuer and audience on the gateway"));
            }
            frp_auth::validate_https_endpoint(&self.issuer)
                .map_err(|_| invalid("auth.oidc.issuer", "set the issuer to an absolute HTTPS URL without credentials, query or fragment"))?;
            if self.audience.trim().is_empty() {
                return Err(invalid("auth.oidc.audience", "set the expected gateway audience in auth.oidc.audience"));
            }
        } else {
            if !self.issuer.is_empty() {
                return Err(invalid("auth.oidc.issuer", "auth.oidc.issuer belongs on the gateway. On the client use token_endpoint for client credentials"));
            }
            if direct {
                if self.token_file.is_some() && self.token_command.is_some() {
                    return Err(invalid("auth.oidc.token_command", "set only one of auth.oidc.token_file and auth.oidc.token_command"));
                }
                if let Some(field) = exchange.or(self.ca_file.as_ref().map(|_| "auth.oidc.ca_file"))
                    .or((!self.audience.is_empty()).then_some("auth.oidc.audience")) {
                    return Err(invalid(field, "choose only one OIDC source. Remove client credentials, ca_file and audience from [auth.oidc] when using token_file or token_command. Use tls.ca_file to verify the gateway"));
                }
                if let Some(argv) = &self.token_command {
                    ExecSource::from_argv(argv)
                        .and_then(|src| src.authorize(policy))
                        .with_context(|| Field("auth.oidc.token_command".into()))?;
                }
            } else if self.client_secret_file.is_none()
                || self.client_id.trim().is_empty()
                || self.token_endpoint.is_empty()
            {
                let field = if self.token_endpoint.is_empty() { "auth.oidc.token_endpoint" }
                    else if self.client_id.trim().is_empty() { "auth.oidc.client_id" }
                    else { "auth.oidc.client_secret_file" };
                return Err(invalid(field, "set token_file, token_command or all of token_endpoint, client_id and client_secret_file under [auth.oidc]. The top-level client_id only identifies the rfrpc instance"));
            } else {
                frp_auth::validate_https_endpoint(&self.token_endpoint)
                    .map_err(|_| invalid("auth.oidc.token_endpoint", "set token_endpoint to an absolute HTTPS URL without credentials, query or fragment"))?;
            }
        }
        Ok(())
    }

    pub(crate) fn authority(&self) -> Result<Authority> {
        Ok(Authority {
            verifier: frp_auth::Verifier::access_tokens(
                &self.issuer,
                &self.audience,
                self.ca_file.as_deref(),
            )
            .context("check auth.oidc.issuer, audience and ca_file")?,
        })
    }

    pub(crate) fn source(&self, policy: ExecPolicy) -> Result<Source> {
        if let Some(path) = &self.token_file {
            return Ok(Source::File(path.clone()));
        }
        if let Some(argv) = &self.token_command {
            return Ok(Source::Exec(
                ExecSource::from_argv(argv)?.authorize(policy)?,
            ));
        }
        let provider = frp_auth::AccessProvider::new(
            &self.token_endpoint,
            &self.client_id,
            &self.scope,
            &self.audience,
            self.ca_file.as_deref(),
        )
        .context("check auth.oidc.token_endpoint, client_id and ca_file")?;
        Ok(Source::Exchange(
            provider,
            self.client_secret_file
                .clone()
                .context("missing auth.oidc.client_secret_file")?,
        ))
    }
}

pub(crate) enum Source {
    File(PathBuf),
    Exec(AuthorizedExec),
    Exchange(frp_auth::AccessProvider, PathBuf),
}

async fn read(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let path = path.to_owned();
    Ok(Zeroizing::new(
        tokio::task::spawn_blocking(move || read_token_file(&path)).await??,
    ))
}

fn check_token(token: &[u8]) -> Result<()> {
    ensure!(
        (1..=MAX_TOKEN).contains(&token.len())
            && token.iter().filter(|&&b| b == b'.').count() == 2
            && token
                .split(|&b| b == b'.')
                .all(|segment| !segment.is_empty())
            && token
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
        "expected one compact JWT access token up to 12 KiB"
    );
    Ok(())
}

impl Source {
    /// Offline CLI verification must neither invoke a command nor contact the IdP.
    pub(crate) fn check_file(&self) -> Result<()> {
        match self {
            Self::File(path) => {
                let value =
                    Zeroizing::new(read_token_file(path).context("read auth.oidc.token_file")?);
                check_token(&value)
            }
            Self::Exchange(_, file) => {
                let value = Zeroizing::new(
                    read_token_file(file).context("read auth.oidc.client_secret_file")?,
                );
                secret_text(&value).map(|_| ())
            }
            Self::Exec(_) => Ok(()),
        }
    }

    pub(crate) async fn refresh(&self, expires: u64) -> Result<Zeroizing<String>> {
        let left = remaining(expires);
        let early = (left / 3).clamp(Duration::from_secs(2), Duration::from_secs(60));
        tokio::time::sleep(left.saturating_sub(early).max(Duration::from_secs(1))).await;
        self.token().await
    }

    async fn token(&self) -> Result<Zeroizing<String>> {
        let token = match self {
            Self::File(path) => read(path).await.context("read auth.oidc.token_file")?,
            Self::Exec(exec) => {
                Zeroizing::new(exec.read().await.context("read auth.oidc.token_command")?)
            }
            Self::Exchange(provider, file) => {
                let secret = read(file)
                    .await
                    .context("read auth.oidc.client_secret_file")?;
                let value = provider.access_token(secret_text(&secret)?).await?;
                Zeroizing::new(value.into_bytes())
            }
        };
        check_token(&token)?;
        Ok(Zeroizing::new(std::str::from_utf8(&token)?.to_owned()))
    }

    pub(crate) async fn prove(
        &self,
        wire: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ) -> Result<()> {
        // The client sent the protocol preface with its account selection.
        // Wait for the server's response before even reading a bearer token.
        preface(wire).await?;
        let token = self.token().await?;
        wire.write_u16(token.len() as u16).await?;
        wire.write_all(token.as_bytes()).await?;
        wire.flush().await?;
        Ok(())
    }
}

fn secret_text(value: &[u8]) -> Result<&str> {
    ensure!(
        !value.is_empty() && !value.iter().any(u8::is_ascii_control),
        "auth.oidc.client_secret_file must contain one secret"
    );
    std::str::from_utf8(value).context("expected a UTF-8 OIDC secret")
}

async fn preface(wire: &mut (impl AsyncRead + Unpin)) -> Result<()> {
    let mut prefix = [0; PREFACE.len()];
    wire.read_exact(&mut prefix).await?;
    ensure!(&prefix == PREFACE, "gateway and client must both use OIDC");
    Ok(())
}

pub(crate) struct Authority {
    verifier: frp_auth::Verifier,
}

impl Authority {
    async fn verify(&self, token: &[u8]) -> Result<(String, u64)> {
        check_token(token)?;
        let (principal, expires) = self.verifier.access(std::str::from_utf8(token)?).await?;
        Ok((principal.subject, expires))
    }

    pub(crate) async fn authenticate(
        self: &Arc<Self>,
        wire: &mut (impl AsyncRead + AsyncWrite + Unpin),
        id: &str,
        expected: Option<&str>,
    ) -> Result<Session> {
        preface(wire).await?;
        wire.write_all(PREFACE).await?;
        wire.flush().await?;
        let size = wire.read_u16().await? as usize;
        ensure!(
            (1..=MAX_TOKEN).contains(&size),
            "invalid OIDC bearer length"
        );
        let mut token = Zeroizing::new(vec![0; size]);
        wire.read_exact(&mut token).await?;
        let (subject, expires) = self.verify(&token).await.context("OIDC access denied")?;
        ensure!(expected == Some(subject.as_str()), "OIDC access denied");
        wire.write_u8(id.len() as u8).await?;
        wire.write_all(id.as_bytes()).await?;
        wire.write_u64(expires).await?;
        wire.flush().await?;
        Ok(Session {
            authority: self.clone(),
            subject,
            expires: AtomicU64::new(expires),
        })
    }
}

pub(crate) async fn accepted(wire: &mut (impl AsyncRead + Unpin), id: &str) -> Result<u64> {
    let size = wire.read_u8().await? as usize;
    let mut actual = vec![0; size];
    wire.read_exact(&mut actual).await?;
    ensure!(
        id.as_bytes() == actual,
        "gateway OIDC confirmation does not match this client instance"
    );
    Ok(wire.read_u64().await?)
}

pub(crate) struct Session {
    authority: Arc<Authority>,
    subject: String,
    expires: AtomicU64,
}

fn remaining(expires: u64) -> Duration {
    Duration::from_secs(expires).saturating_sub(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::MAX),
    )
}

impl Session {
    fn left(&self) -> Duration {
        remaining(self.expires.load(Ordering::Relaxed))
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(!self.left().is_zero(), "OIDC access token expired");
        Ok(())
    }

    // A failed refresh never invalidates a still-valid lease and never extends
    // it. Only the control task writes this deadline, one renewal at a time.
    pub(crate) async fn renew(&self, token: Zeroizing<String>) -> Result<u64> {
        let old = self.expires.load(Ordering::Relaxed);
        let updated = self.authority.verify(token.as_bytes()).await;
        self.check()?;
        if let Ok((subject, expires)) = updated {
            if subject == self.subject && expires > old {
                self.expires.store(expires, Ordering::Relaxed);
                return Ok(expires);
            }
        }
        Ok(old)
    }

    pub(crate) async fn elapsed(session: Option<&Self>) {
        let Some(session) = session else {
            return std::future::pending().await;
        };
        loop {
            let left = session.left();
            if left.is_zero() {
                return;
            }
            tokio::time::sleep(left.min(Duration::from_secs(1))).await;
        }
    }
}

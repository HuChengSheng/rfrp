use crate::{endpoint, http, response};
use anyhow::{bail, ensure, Context, Result};
use jsonwebtoken::{decode, errors::ErrorKind, Algorithm, Validation};
use serde::Deserialize;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OnceCell};
mod signature;
use signature::{KeySet, PublicKey, SigningAlgorithm, SigningKey, Token};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ServerSettings {
    issuer: String,
    audience: String,
    skip_expiry_check: bool,
    skip_issuer_check: bool,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
    #[serde(default)]
    id_token_signing_alg_values_supported: Vec<String>,
}

/// Stable identity of a login. Subjects are local to their issuer.
#[derive(Deserialize, Clone, PartialEq, Eq)]
pub struct Principal {
    #[serde(rename = "iss")]
    pub issuer: String,
    #[serde(rename = "sub")]
    pub subject: String,
}

struct Provider {
    jwks: reqwest::Url,
    algorithms: Vec<SigningAlgorithm>,
}

#[derive(Default)]
struct Keys {
    set: Option<(Instant, Arc<Vec<SigningKey>>)>,
}

impl Keys {
    fn current(&self) -> Option<Arc<Vec<SigningKey>>> {
        self.set
            .as_ref()
            .filter(|(loaded, _)| loaded.elapsed() < Duration::from_secs(300))
            .map(|(_, keys)| keys.clone())
    }
}

pub struct Verifier {
    issuer: String,
    audience: String,
    skip_expiry: bool,
    skip_issuer: bool,
    http: reqwest::Client,
    provider: OnceCell<Provider>,
    keys: Mutex<Keys>,
    // Only cache misses serialize on this gate. A slow network fetch must
    // not hold the lock used by cached logins, heartbeats and work streams.
    refresh: Mutex<Option<Instant>>,
}

impl Verifier {
    pub fn access_tokens(
        issuer: &str,
        audience: &str,
        ca: Option<&std::path::Path>,
    ) -> Result<Self> {
        crate::secure_endpoint(issuer)?;
        ensure!(
            !audience.trim().is_empty(),
            "auth.oidc.audience is required"
        );
        let mut builder = http().https_only(true).no_proxy();
        if let Some(path) = ca {
            builder = crate::with_roots(builder, path)?;
        }
        Ok(Self {
            issuer: issuer.into(),
            audience: audience.into(),
            skip_expiry: false,
            skip_issuer: false,
            http: builder.build()?,
            provider: OnceCell::new(),
            keys: Default::default(),
            refresh: Default::default(),
        })
    }

    /// Access tokens have an explicit type and a signed, absolute deadline.
    /// The compatibility verifier also accepts ID tokens, so keep these
    /// constraints local to callers that require an access token.
    pub async fn access(&self, raw: &str) -> Result<(Principal, u64)> {
        ensure!(
            !self.skip_expiry && !self.skip_issuer && !self.audience.is_empty(),
            "strict OIDC policy required"
        );
        let principal = self.principal(raw).await?;
        let expires = signature::access_expiry(raw, self)?;
        Ok((principal, expires))
    }

    pub fn new(cfg: &ServerSettings) -> Result<Self> {
        let url = endpoint(&cfg.issuer).context("invalid auth.oidc.issuer")?;
        ensure!(
            url.query().is_none(),
            "OIDC issuer must not contain a query"
        );
        Ok(Self {
            issuer: cfg.issuer.clone(),
            audience: cfg.audience.clone(),
            skip_expiry: cfg.skip_expiry_check,
            skip_issuer: cfg.skip_issuer_check,
            http: http().build()?,
            provider: OnceCell::new(),
            keys: Default::default(),
            refresh: Default::default(),
        })
    }

    async fn discover(&self) -> Result<Provider> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.issuer.trim_end_matches('/')
        );
        let doc: Discovery = response(
            self.http
                .get(url)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?,
            1024 * 1024,
        )
        .await?;
        ensure!(doc.issuer == self.issuer, "OIDC discovery issuer mismatch");
        let jwks = endpoint(&doc.jwks_uri).context("invalid OIDC jwks_uri")?;
        ensure!(
            endpoint(&self.issuer)?.scheme() != "https" || jwks.scheme() == "https",
            "JWKS endpoint requires HTTPS"
        );
        let algorithms = if doc.id_token_signing_alg_values_supported.is_empty() {
            vec![SigningAlgorithm::Standard(Algorithm::RS256)]
        } else {
            doc.id_token_signing_alg_values_supported
                .iter()
                .filter_map(|s| SigningAlgorithm::parse(s))
                .collect()
        };
        ensure!(
            !algorithms.is_empty(),
            "issuer advertises no supported signing algorithm"
        );
        Ok(Provider { jwks, algorithms })
    }

    fn verify_with(&self, token: &Token<'_>, keys: &[SigningKey]) -> Result<Option<Principal>> {
        let SigningAlgorithm::Standard(alg) = token.algorithm else {
            return token.verify_es512(keys, self);
        };
        let mut policy = Validation::new(alg);
        policy.leeway = 0;
        policy.validate_exp = !self.skip_expiry;
        policy.validate_nbf = !self.skip_expiry;
        // skipIssuerCheck relaxes the configured value for initial admission.
        // Scope subsequent authentication to the issuer actually signed in the token.
        let mut required = vec!["sub", "iss"];
        if !self.skip_expiry {
            required.push("exp");
        }
        if !self.skip_issuer {
            policy.set_issuer(&[&self.issuer]);
        }
        if self.audience.is_empty() {
            policy.validate_aud = false;
        } else {
            required.push("aud");
            policy.set_audience(&[&self.audience]);
        }
        policy.set_required_spec_claims(&required);
        for key in keys {
            let PublicKey::Standard(public) = &key.public else {
                continue;
            };
            if !key.matches(token) || public.family() != alg.family() {
                continue;
            }
            match decode::<Principal>(token.raw, public, &policy) {
                Ok(valid)
                    if !valid.claims.subject.trim().is_empty()
                        && !valid.claims.issuer.trim().is_empty() =>
                {
                    return Ok(Some(valid.claims));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::InvalidSignature | ErrorKind::InvalidAlgorithm
                    ) =>
                {
                    continue
                }
                _ => bail!("invalid OIDC token claims"),
            }
        }
        Ok(None)
    }

    pub async fn subject(&self, token: &str) -> Result<String> {
        Ok(self.principal(token).await?.subject)
    }

    pub async fn principal(&self, token: &str) -> Result<Principal> {
        tokio::time::timeout(Duration::from_secs(8), self.verify_token(token))
            .await
            .context("OIDC verification timed out")?
    }

    async fn verify_token(&self, token: &str) -> Result<Principal> {
        let token = Token::parse(token)?;
        let provider = self.provider.get_or_try_init(|| self.discover()).await?;
        ensure!(
            provider.algorithms.contains(&token.algorithm),
            "OIDC signing algorithm outside discovery metadata"
        );
        let cached = self.keys.lock().await.current();
        if let Some(keys) = &cached {
            if let Some(principal) = self.verify_with(&token, keys)? {
                return Ok(principal);
            }
        }
        // Coalesce rotations (including a reused kid) and bound refetches caused by invalid tokens.
        let mut last_attempt = self.refresh.lock().await;
        let current = self.keys.lock().await.current();
        let refreshed = current
            .as_ref()
            .is_some_and(|keys| cached.as_ref().is_none_or(|old| !Arc::ptr_eq(old, keys)));
        let keys = if refreshed {
            current.context("OIDC keys unavailable")?
        } else if last_attempt.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            // This exact snapshot just failed. Never retry a signature with
            // unchanged keys or extend a snapshot past its maximum age.
            bail!("unrecognized OIDC key or invalid signature")
        } else {
            *last_attempt = Some(Instant::now());
            let keys: KeySet = response(
                self.http
                    .get(provider.jwks.clone())
                    .send()
                    .await
                    .map_err(reqwest::Error::without_url)?,
                1024 * 1024,
            )
            .await?;
            let keys = Arc::new(keys.signing_keys()?);
            self.keys.lock().await.set = Some((Instant::now(), keys.clone()));
            keys
        };
        drop(last_attempt);
        self.verify_with(&token, &keys)?
            .context("unrecognized OIDC key or invalid signature")
    }
}

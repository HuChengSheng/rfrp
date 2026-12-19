use crate::{endpoint, http, response};
use anyhow::{ensure, Context, Result};
use rfrp_config::compat::{read_token_file, AuthorizedExec, ExecPolicy, TokenSource};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ClientSettings {
    #[serde(rename = "clientID")]
    client_id: String,
    client_secret: String,
    scope: String,
    audience: String,
    #[serde(rename = "tokenEndpointURL")]
    token_endpoint: String,
    additional_endpoint_params: BTreeMap<String, String>,
    trusted_ca_file: PathBuf,
    insecure_skip_verify: bool,
    #[serde(rename = "proxyURL")]
    proxy_url: String,
    token_source: Option<TokenSource>,
}

pub enum Client {
    File(PathBuf),
    Exec(AuthorizedExec),
    Credentials(Credentials),
}

pub struct Credentials {
    provider: AccessProvider,
    secret: String,
    state: Mutex<State>,
}

pub struct AccessProvider {
    http: reqwest::Client,
    url: reqwest::Url,
    id: String,
    form: BTreeMap<String, String>,
}
#[derive(Default)]
struct State {
    cached: Option<(Instant, String)>,
    form_auth: bool,
    cache_enabled: Option<bool>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Option<serde_json::Value>,
}

impl ClientSettings {
    fn check_tls(&self) -> Result<()> {
        ensure!(
            !self.insecure_skip_verify,
            "auth.oidc.insecureSkipVerify=true is not supported. Remove this setting and use an HTTPS token endpoint. For a private CA, set auth.oidc.trustedCaFile to its PEM file."
        );
        Ok(())
    }

    pub fn external_source(&self, policy: ExecPolicy) -> Result<Option<Client>> {
        self.check_tls()?;
        if let Some(source) = &self.token_source {
            let cfg = self;
            ensure!(
                cfg.client_id.is_empty()
                    && cfg.client_secret.is_empty()
                    && cfg.scope.is_empty()
                    && cfg.audience.is_empty()
                    && cfg.token_endpoint.is_empty()
                    && cfg.additional_endpoint_params.is_empty()
                    && cfg.trusted_ca_file.as_os_str().is_empty()
                    && cfg.proxy_url.is_empty(),
                "auth.oidc.tokenSource is exclusive with other OIDC fields"
            );
            return Ok(Some(match source {
                TokenSource::File { file } => {
                    ensure!(
                        !file.path.as_os_str().is_empty(),
                        "auth.oidc.tokenSource.file.path is required"
                    );
                    Client::File(file.path.clone())
                }
                TokenSource::Exec { exec } => Client::Exec(exec.authorize(policy)?),
            }));
        }
        Ok(None)
    }
}

impl AccessProvider {
    /// A fresh client-credentials grant for a rotating secret. Never cache
    /// the response beyond the lifetime of this grant or use a proxy from env.
    pub fn new(
        endpoint: &str,
        id: &str,
        scope: &str,
        audience: &str,
        ca: Option<&std::path::Path>,
    ) -> Result<Self> {
        let url = crate::secure_endpoint(endpoint)?;
        ensure!(!id.trim().is_empty(), "auth.oidc.client_id is required");
        let mut builder = http().https_only(true).no_proxy();
        if let Some(path) = ca {
            builder = crate::with_roots(builder, path)?;
        }
        let mut form = BTreeMap::from([("grant_type".into(), "client_credentials".into())]);
        for (key, value) in [("scope", scope), ("audience", audience)] {
            if !value.is_empty() {
                form.insert(key.into(), value.into());
            }
        }
        Ok(Self {
            http: builder.build()?,
            url,
            id: id.into(),
            form,
        })
    }
}

impl Client {
    pub fn from_credentials(cfg: &ClientSettings) -> Result<Self> {
        cfg.check_tls()?;
        ensure!(!cfg.client_id.is_empty(), "auth.oidc.clientID is required");
        let url = endpoint(&cfg.token_endpoint).context("invalid auth.oidc.tokenEndpointURL")?;
        let mut form = cfg.additional_endpoint_params.clone();
        ensure!(
            !form.contains_key("scope")
                && !form.contains_key("grant_type")
                && !form.contains_key("client_secret")
                && !form.contains_key("client_id"),
            "reserved OIDC token endpoint parameter"
        );
        form.insert("grant_type".into(), "client_credentials".into());
        if !cfg.scope.is_empty() {
            form.insert("scope".into(), cfg.scope.clone());
        }
        if !cfg.audience.is_empty() {
            ensure!(
                form.insert("audience".into(), cfg.audience.clone())
                    .is_none(),
                "duplicate OIDC audience"
            );
        }
        let mut builder = http();
        if !cfg.trusted_ca_file.as_os_str().is_empty() {
            builder = crate::with_roots(builder, &cfg.trusted_ca_file)
                .context("read auth.oidc.trustedCaFile")?;
        }
        if !cfg.proxy_url.is_empty() {
            builder = builder.proxy(
                reqwest::Proxy::all(&cfg.proxy_url)
                    .map_err(|_| anyhow::anyhow!("invalid auth.oidc.proxyURL"))?,
            );
        } else if !cfg.trusted_ca_file.as_os_str().is_empty() {
            builder = builder.no_proxy();
        }
        Ok(Self::Credentials(Credentials {
            provider: AccessProvider {
                http: builder.build()?,
                url,
                id: cfg.client_id.clone(),
                form,
            },
            secret: cfg.client_secret.clone(),
            state: Default::default(),
        }))
    }

    pub async fn token(&self) -> Result<String> {
        let deadline = Duration::from_secs(8);
        match self {
            Self::Exec(helper) => return Self::external_token(&helper.read().await?),
            Self::File(path) => tokio::time::timeout(deadline, Self::read_file(path)).await,
            Self::Credentials(client) => tokio::time::timeout(deadline, client.token()).await,
        }
        .context("OIDC token acquisition timed out")?
    }

    async fn read_file(path: &std::path::Path) -> Result<String> {
        let path = path.to_owned();
        let data = tokio::task::spawn_blocking(move || read_token_file(&path))
            .await
            .context("OIDC token reader stopped")??;
        Self::external_token(&data)
    }

    fn external_token(data: &[u8]) -> Result<String> {
        let token = std::str::from_utf8(data).context("OIDC token must be UTF-8")?;
        ensure!(!token.is_empty(), "empty OIDC token");
        Ok(token.to_owned())
    }
}

impl AccessProvider {
    pub async fn access_token(&self, secret: &str) -> Result<String> {
        let token: TokenResponse = response(self.request(false, secret).await?, 128 * 1024).await?;
        ensure!(!token.access_token.is_empty(), "empty OIDC access token");
        Ok(token.access_token)
    }

    async fn request(&self, form_auth: bool, secret: &str) -> Result<reqwest::Response> {
        let mut params = self.form.clone();
        let mut request = self.http.post(self.url.clone());
        if form_auth {
            params.insert("client_id".into(), self.id.clone());
            params.insert("client_secret".into(), secret.to_owned());
        } else {
            let escape =
                |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            request = request.basic_auth(escape(&self.id), Some(escape(secret)));
        }
        Ok(request
            .form(&params)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?)
    }
}

impl Credentials {
    async fn token(&self) -> Result<String> {
        let mut state = self.state.lock().await;
        if let Some((expiry, token)) = &state.cached {
            if *expiry > Instant::now() {
                return Ok(token.clone());
            }
        }
        let started = Instant::now();
        let mut reply = self.provider.request(state.form_auth, &self.secret).await?;
        let retry_form = !state.form_auth && matches!(reply.status().as_u16(), 400 | 401);
        if retry_form {
            reply = self.provider.request(true, &self.secret).await?;
        }
        let token: TokenResponse = response(reply, 128 * 1024).await?;
        ensure!(
            !token.access_token.is_empty(),
            "token endpoint returned an empty access_token"
        );
        if retry_form {
            state.form_auth = true;
        }
        let ttl = match token.expires_in {
            None => 0,
            Some(value) => value
                .as_i64()
                .or_else(|| value.as_str()?.parse().ok())
                .context("invalid expires_in")?,
        };
        let cache_enabled = *state.cache_enabled.get_or_insert(ttl > 0);
        state.cached = if cache_enabled && ttl > 10 {
            started
                .checked_add(Duration::from_secs((ttl - 10) as u64))
                .map(|t| (t, token.access_token.clone()))
        } else {
            None
        };
        Ok(token.access_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oidc_rejects_disabling_certificate_checks_before_loading_credentials() {
        let cfg: ClientSettings = serde_json::from_str(
            r#"{"insecureSkipVerify":true,"trustedCaFile":"missing.pem"}"#,
        ).unwrap();
        for error in [
            cfg.external_source(ExecPolicy::default()).err().unwrap(),
            Client::from_credentials(&cfg).err().unwrap(),
        ] {
            let message = error.to_string();
            assert!(message.contains("auth.oidc.insecureSkipVerify"));
            assert!(message.contains("auth.oidc.trustedCaFile"));
            assert!(!message.contains("missing.pem"));
        }
        ClientSettings::default().check_tls().unwrap();
    }
}

//! OIDC provider discovery, verification and client credentials.
mod client;
mod verifier;
pub use client::{AccessProvider, Client, ClientSettings};
pub use verifier::{Principal, ServerSettings, Verifier};

use anyhow::{ensure, Context, Result};
use reqwest::{ClientBuilder, Response, Url};
use serde::de::DeserializeOwned;
use std::time::Duration;

fn endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow::anyhow!("invalid OIDC endpoint URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "OIDC endpoint must be an absolute HTTP(S) URL without user information or fragment"
    );
    Ok(url)
}

fn http() -> ClientBuilder {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
}

fn with_roots(mut builder: ClientBuilder, path: &std::path::Path) -> Result<ClientBuilder> {
    let certs =
        reqwest::Certificate::from_pem_bundle(&std::fs::read(path).context("read OIDC CA file")?)?;
    ensure!(!certs.is_empty(), "empty OIDC CA file");
    builder = builder.tls_built_in_root_certs(false);
    for cert in certs {
        builder = builder.add_root_certificate(cert);
    }
    Ok(builder)
}

pub fn validate_https_endpoint(value: &str) -> Result<()> {
    secure_endpoint(value).map(|_| ())
}

fn secure_endpoint(value: &str) -> Result<Url> {
    let url = endpoint(value)?;
    ensure!(
        url.scheme() == "https" && url.query().is_none(),
        "OIDC requires an absolute HTTPS URL without query parameters"
    );
    Ok(url)
}

async fn response<T: DeserializeOwned>(mut reply: Response, limit: usize) -> Result<T> {
    ensure!(
        reply.status().is_success(),
        "OIDC endpoint returned HTTP {}",
        reply.status()
    );
    ensure!(
        reply.content_length().unwrap_or(0) <= limit as u64,
        "OIDC response too large"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(reqwest::Error::without_url)? {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "OIDC response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid OIDC JSON response"))
}

//! OIDC for the frp compatibility protocol.
mod client;
mod verifier;
pub use client::{Client, ClientSettings};
pub use verifier::{Principal, ServerSettings, Verifier};

use anyhow::{ensure, Result};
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

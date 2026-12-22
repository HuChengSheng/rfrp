//! HTTP CONNECT, shared by native and frp clients. The caller supplies
//! credentials, and may negotiate one challenge on the same socket.
use crate::websocket::BoxedIo;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{
    body::Bytes,
    header::{HeaderValue, HOST, PROXY_AUTHORIZATION, USER_AGENT},
    Request, StatusCode,
};
use hyper_util::rt::TokioIo;
use std::net::IpAddr;

#[derive(Debug)]
pub struct Refused(pub u16);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP proxy CONNECT refused with status {}", self.0)
    }
}
impl std::error::Error for Refused {}

pub fn basic(user: &[u8], password: &[u8]) -> Result<HeaderValue> {
    let plain = zeroize::Zeroizing::new([user, b":", password].concat());
    let mut value = zeroize::Zeroizing::new(String::from("Basic "));
    STANDARD.encode_string(plain.as_slice(), &mut value);
    let mut header = HeaderValue::from_str(&value)?;
    header.set_sensitive(true);
    Ok(header)
}

// The one retry consumes this socket's authentication state.
type Challenge<'a> = dyn FnOnce(&hyper::HeaderMap) -> Result<HeaderValue> + Send + 'a;

pub async fn tunnel(
    socket: BoxedIo,
    host: &str,
    port: u16,
    user_agent: &'static str,
    initial: Option<HeaderValue>,
    challenge: Option<Box<Challenge<'_>>>,
) -> Result<BoxedIo> {
    let authority = match host.parse::<IpAddr>() {
        Ok(ip) => std::net::SocketAddr::new(ip, port).to_string(),
        Err(_) => format!("{host}:{port}"),
    };
    let target = hyper::Uri::builder()
        .authority(authority.as_str())
        .build()
        .context("invalid HTTP CONNECT destination")?;
    let request = |authorization: Option<HeaderValue>| {
        let mut builder = Request::connect(target.clone())
            .header(HOST, &authority)
            .header(USER_AGENT, user_agent);
        if let Some(mut value) = authorization {
            value.set_sensitive(true);
            builder = builder.header(PROXY_AUTHORIZATION, value);
        }
        builder.body(Empty::<Bytes>::new())
    };
    let (mut sender, driver) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(socket))
        .await?;
    // Drive the upgrade in this future so cancellation closes the physical
    // connection and Hyper preserves bytes buffered after the response.
    let handshake = async {
        let mut response = sender
            .send_request(request(initial)?)
            .await
            .context("HTTP proxy CONNECT")?;
        if let Some(respond) =
            challenge.filter(|_| response.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED)
        {
            let authorization = respond(response.headers())?;
            // Keep the challenge and the single retry on this physical connection.
            Limited::new(response.into_body(), 64 * 1024)
                .collect()
                .await
                .map_err(|_| anyhow::anyhow!("invalid or oversized NTLM proxy response body"))?;
            sender
                .ready()
                .await
                .context("NTLM proxy connection closed")?;
            response = sender
                .send_request(request(Some(authorization))?)
                .await
                .context("NTLM proxy CONNECT")?;
        }
        ensure!(
            response.status() == StatusCode::OK,
            Refused(response.status().as_u16())
        );
        Ok::<_, anyhow::Error>(hyper::upgrade::on(response).await?)
    };
    // A proxy may close TLS immediately after a 407. Hyper can deliver the
    // response and report the missing close_notify in the same poll. Keep
    // the HTTP rejection instead of replacing it with the later EOF.
    tokio::pin!(handshake);
    let upgraded = tokio::select! {
        result = &mut handshake => result?,
        _ = driver.with_upgrades() => handshake.await?,
    };
    Ok(Box::new(TokioIo::new(upgraded)))
}

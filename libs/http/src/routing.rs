//! Host parsing shared by the native and frp gateway frontends.
use anyhow::{ensure, Result};
use std::io::Cursor;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Never let an encoded separator or dot segment change the route after dispatch.
pub fn route_path(path: &str) -> Option<std::borrow::Cow<'_, str>> {
    if !path.starts_with('/') || path.contains("//") || path.contains('\\') {
        return None;
    }
    let raw = path.as_bytes();
    for (i, &b) in raw.iter().enumerate() {
        if b == b'%' {
            let digits = path.get(i + 1..i + 3)?;
            if !digits.as_bytes().iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            match u8::from_str_radix(digits, 16) {
                Ok(b'/' | b'\\' | b'%' | b'?' | b'#' | 0..=31 | 127) | Err(_) => return None,
                _ => {}
            }
        }
    }
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    if decoded.split('/').any(|s| matches!(s, "." | "..")) {
        return None;
    }
    Some(decoded)
}

pub fn domain(raw: &str) -> Result<String> {
    let name = raw.strip_suffix('.').unwrap_or(raw);
    ensure!(
        !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|l| !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')),
        "expected an exact DNS name"
    );
    Ok(name.to_ascii_lowercase())
}
pub fn domain_pattern(raw: &str) -> Result<String> {
    if raw == "*" {
        return Ok(raw.to_owned());
    }
    if let Some(suffix) = raw.strip_prefix("*.") {
        return Ok(format!("*.{}", domain(suffix)?));
    }
    domain(raw)
}

/// Return all consumed bytes, including any records after ClientHello in the same read.
pub async fn client_hello(
    socket: &mut (impl AsyncRead + Unpin),
) -> Result<(Option<String>, Vec<u8>)> {
    let mut prefix = Vec::new();
    let mut acceptor = tokio_rustls::rustls::server::Acceptor::default();
    loop {
        let mut buf = [0; 4096];
        let n = socket.read(&mut buf).await?;
        ensure!(
            n > 0 && prefix.len() + n <= 65536,
            "invalid or oversized TLS ClientHello"
        );
        prefix.extend_from_slice(&buf[..n]);
        let mut data = Cursor::new(&buf[..n]);
        while data.position() < n as u64 {
            ensure!(acceptor.read_tls(&mut data)? > 0, "invalid TLS record");
            if let Some(hello) = acceptor
                .accept()
                .map_err(|_| anyhow::anyhow!("invalid TLS ClientHello"))?
            {
                let host = hello.client_hello().server_name().map(str::to_owned);
                return Ok::<_, anyhow::Error>((host, prefix));
            }
        }
    }
}

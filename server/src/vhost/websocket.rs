//! RFC 8441 on the visitor stream, RFC 6455 on the registered HTTP backend.
//! Both peers retain their frame roles, including the visitor's masking.
use hyper::{header::{self, HeaderValue}, HeaderMap, Method, Request, Response, StatusCode, Version};
use std::collections::HashSet;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use hyper::body::Bytes;

fn single(headers: &HeaderMap, name: header::HeaderName) -> Option<&HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

pub(super) fn validate<B>(request: &Request<B>) -> bool {
    let headers = request.headers();
    request.version() == Version::HTTP_2
        && request.method() == Method::CONNECT
        && request.uri().authority().is_some()
        && request.uri().path().starts_with('/')
        && single(headers, header::SEC_WEBSOCKET_VERSION).is_some_and(|v| v == "13")
        && !headers.contains_key(header::SEC_WEBSOCKET_KEY)
        && !headers.contains_key(header::SEC_WEBSOCKET_ACCEPT)
        && !headers.contains_key(header::CONNECTION)
        && !headers.contains_key(header::UPGRADE)
        && !headers.contains_key(header::CONTENT_LENGTH)
        && !headers.contains_key(header::HOST)
        && headers.get_all(header::AUTHORIZATION).iter().count() <= 1
        && headers.get_all(header::ORIGIN).iter().count() <= 1
}

// Policy rewrites may change routing headers but must not splice in a
// different handshake or negotiate options the visitor never offered.
pub(super) fn rewrites_handshake(headers: &HeaderMap) -> bool {
    headers.keys().any(|key| key.as_str().starts_with("sec-websocket-"))
}

pub(super) struct Challenge {
    expected: String,
    protocols: HashSet<String>,
    extensions: HashSet<String>,
}

fn token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

// Bound work by the header list size, including for many small extensions.
fn offers(headers: &HeaderMap, name: header::HeaderName, extensions: bool) -> Option<HashSet<String>> {
    let mut offered = HashSet::new();
    for line in headers.get_all(name).iter() {
        for value in line.to_str().ok()?.split(',') {
            let name = if extensions { extension_name(value) } else { value.trim() };
            if !token(name) { return None; }
            offered.insert(name.to_owned());
        }
    }
    Some(offered)
}

impl Challenge {
    pub(super) fn prepare<B>(request: &mut Request<B>) -> Option<Self> {
        *request.method_mut() = Method::GET;
        request.extensions_mut().remove::<h2::ext::Protocol>();
        let headers = request.headers_mut();
        let (key, expected) = frp_wire::websocket::http1_challenge();
        headers.insert(header::SEC_WEBSOCKET_KEY, key);
        Some(Self {
            expected,
            protocols: offers(headers, header::SEC_WEBSOCKET_PROTOCOL, false)?,
            extensions: offers(headers, header::SEC_WEBSOCKET_EXTENSIONS, true)?,
        })
    }

    pub(super) fn accepts<B>(&self, response: &Response<B>) -> bool {
        let headers = response.headers();
        if response.version() != Version::HTTP_11
            || response.status() != StatusCode::SWITCHING_PROTOCOLS
            || !single(headers, header::UPGRADE).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
            || !frp_wire::http_headers::has_token(headers, header::CONNECTION, "upgrade")
            || !single(headers, header::SEC_WEBSOCKET_ACCEPT).is_some_and(|v| v == self.expected.as_str())
            || headers.contains_key(header::SEC_WEBSOCKET_KEY)
            || headers.contains_key(header::CONTENT_LENGTH)
            || headers.contains_key(header::TRANSFER_ENCODING)
        {
            return false;
        }
        if headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL) {
            let Some(selected) = single(headers, header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|v| v.to_str().ok()) else { return false };
            if !self.protocols.contains(selected) { return false; }
        }
        // Relay negotiated parameters unchanged. The two WebSocket endpoints
        // own extension-specific option validation.
        offers(headers, header::SEC_WEBSOCKET_EXTENSIONS, true)
            .is_some_and(|selected| selected.is_subset(&self.extensions))
    }
}

fn extension_name(part: &str) -> &str {
    part.split(';').next().unwrap_or_default().trim()
}

// Browsers may attach END_STREAM to the masked WebSocket Close frame.
// frpc can close both directions as soon as it sees a work-stream FIN.
// Leave the backend write half open while draining its Close reply.
pub(super) async fn relay(
    mut recv: h2::RecvStream,
    mut send: h2::SendStream<Bytes>,
    backend: impl AsyncRead + AsyncWrite + Unpin,
) -> anyhow::Result<()> {
    let (mut br, mut bw) = tokio::io::split(backend);
    let upload = async {
        while let Some(data) = recv.data().await {
            let data = data?;
            bw.write_all(&data).await?;
            recv.flow_control().release_capacity(data.len())?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let download = async {
        let mut buf = vec![0; 16 * 1024];
        loop {
            let n = br.read(&mut buf).await?;
            if n == 0 { break; }
            super::http2::send_chunk(&mut send, Bytes::copy_from_slice(&buf[..n])).await?;
        }
        send.send_data(Bytes::new(), true)?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(download);
    tokio::select! {
        result = upload => {
            result?;
            tokio::time::timeout(std::time::Duration::from_secs(2), download).await??;
        }
        result = &mut download => { result?; }
    }
    Ok(())
}

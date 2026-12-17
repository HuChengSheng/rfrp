//! Binary WebSocket transport for frp v0.72.0.
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures::{Sink, Stream};
use std::{
    io,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_tungstenite::{
    tungstenite::{
        client::IntoClientRequest,
        handshake::{
            client::{generate_request, Response},
            derive_accept_key,
            machine::TryParse,
            server::{create_response, write_response, Request},
        },
        http::{header, HeaderMap, HeaderValue, StatusCode},
        protocol::{Role, WebSocketConfig},
        Bytes, Message,
    },
    WebSocketStream,
};

pub const PATH: &str = "/~!frp";

/// Fresh HTTP/1 challenge for one translated WebSocket opening handshake.
pub fn http1_challenge() -> (HeaderValue, String) {
    use tokio_tungstenite::tungstenite::handshake::client::generate_key;
    let key = generate_key();
    let expected = derive_accept_key(key.as_bytes());
    (
        HeaderValue::from_str(&key).expect("base64 WebSocket key"),
        expected,
    )
}
const WRITE_CHUNK: usize = 16 * 1024;

pub trait TransportIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> TransportIo for T {}
pub type BoxedIo = Box<dyn TransportIo>;

fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(8 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(128 * 1024)
        .max_frame_size(Some(8 * 1024 * 1024))
        .max_message_size(Some(8 * 1024 * 1024))
}

// Use tungstenite's HTTP parser and frame codec, with the same handshake
// budgets as its default handshake machine. Both directions need the full
// Connection field list, including tokens on subsequent header lines.
async fn read_head<H: TryParse>(io: &mut impl TransportIo) -> Result<(H, Vec<u8>)> {
    const LIMIT: usize = 64 * 1024;
    let mut buffer = Vec::with_capacity(4096);
    let mut block = [0u8; 4096];
    for reads in 1..=512 {
        let room = (LIMIT - buffer.len()).min(block.len());
        ensure!(room > 0, "WebSocket handshake exceeds 64 KiB");
        let n = io.read(&mut block[..room]).await?;
        ensure!(n > 0, "incomplete WebSocket handshake");
        buffer.extend_from_slice(&block[..n]);
        ensure!(
            reads <= 64 || buffer.len() >= reads * 128,
            "excessive WebSocket handshake fragments"
        );
        if let Some((size, message)) = H::try_parse(&buffer)? {
            return Ok((message, buffer.split_off(size)));
        }
    }
    anyhow::bail!("too many WebSocket handshake reads")
}

fn single<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<&'a HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing WebSocket {name}"))?;
    ensure!(values.next().is_none(), "duplicate WebSocket {name}");
    Ok(value)
}

fn upgrade(headers: &HeaderMap) -> Result<()> {
    ensure!(
        crate::http_headers::has_token(headers, header::CONNECTION, "upgrade"),
        "missing WebSocket Connection upgrade token"
    );
    ensure!(
        single(headers, "upgrade")?
            .as_bytes()
            .eq_ignore_ascii_case(b"websocket"),
        "invalid WebSocket Upgrade header"
    );
    Ok(())
}

pub async fn connect(
    mut io: impl TransportIo + 'static,
    authority: &str,
    secure: bool,
) -> Result<BoxedIo> {
    let scheme = if secure { "wss" } else { "ws" };
    let mut request = format!("{scheme}://{authority}{PATH}").into_client_request()?;
    request.headers_mut().insert(
        "origin",
        HeaderValue::from_str(&format!("http://{authority}"))?,
    );
    let (request, key) = generate_request(request)?;
    io.write_all(&request).await?;
    io.flush().await?;
    let (response, tail) = read_head::<Response>(&mut io).await?;
    ensure!(
        response.status() == StatusCode::SWITCHING_PROTOCOLS,
        "WebSocket upgrade returned HTTP {}",
        response.status()
    );
    let headers = response.headers();
    upgrade(headers)?;
    ensure!(
        single(headers, "sec-websocket-accept")?.as_bytes()
            == derive_accept_key(key.as_bytes()).as_bytes(),
        "WebSocket accept key mismatch"
    );
    // frp requests neither extensions nor subprotocols. Never enter the
    // binary stream if an intermediary has selected one on our behalf.
    ensure!(
        !headers.contains_key("sec-websocket-extensions"),
        "unexpected WebSocket extension"
    );
    ensure!(
        !headers.contains_key("sec-websocket-protocol"),
        "unexpected WebSocket subprotocol"
    );
    let ws = WebSocketStream::from_partially_read(io, tail, Role::Client, Some(config())).await;
    Ok(Box::new(ByteStream::new(ws)))
}

pub async fn accept(mut io: impl TransportIo + 'static) -> Result<BoxedIo> {
    let (mut request, tail) = read_head::<Request>(&mut io).await?;
    ensure!(tail.is_empty(), "unexpected bytes before WebSocket upgrade");
    let headers = request.headers_mut();
    upgrade(headers)?;
    ensure!(
        !single(headers, "host")?.is_empty(),
        "missing WebSocket host"
    );
    ensure!(
        single(headers, "sec-websocket-version")? == "13",
        "unsupported WebSocket version"
    );
    let key = single(headers, "sec-websocket-key")?;
    ensure!(
        key.len() == 24 && STANDARD.decode(key).is_ok_and(|v| v.len() == 16),
        "invalid WebSocket key"
    );
    // create_response looks at just the first field. Normalize after the
    // list has been checked and before deriving the handshake response.
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    let response = create_response(&request)?;
    if request.uri().path() != PATH {
        io.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        io.flush().await?;
        anyhow::bail!("unknown WebSocket transport path");
    }
    let mut bytes = Vec::new();
    write_response(&mut bytes, &response)?;
    io.write_all(&bytes).await?;
    io.flush().await?;
    let ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(config())).await;
    Ok(Box::new(ByteStream::new(ws)))
}

struct ByteStream<S> {
    ws: WebSocketStream<S>,
    unread: Bytes,
    eof: bool,
    flush_close: bool,
}

impl<S> ByteStream<S> {
    fn new(ws: WebSocketStream<S>) -> Self {
        Self {
            ws,
            unread: Bytes::new(),
            eof: false,
            flush_close: false,
        }
    }
}

impl<S: TransportIo> AsyncRead for ByteStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        while self.unread.is_empty() && !self.eof {
            match ready!(Pin::new(&mut self.ws).poll_next(cx))
                .transpose()
                .map_err(io::Error::other)?
            {
                Some(Message::Binary(bytes)) => self.unread = bytes,
                Some(Message::Ping(_) | Message::Pong(_)) => continue,
                Some(Message::Close(_)) => {
                    self.eof = true;
                    self.flush_close = true;
                }
                None => self.eof = true,
                _ => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "expected binary WebSocket data",
                    )))
                }
            }
        }
        if self.flush_close {
            ready!(Pin::new(&mut self.ws).poll_flush(cx)).map_err(io::Error::other)?;
            self.flush_close = false;
        }
        let len = self.unread.len().min(out.remaining());
        out.put_slice(&self.unread.split_to(len));
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::{client_async, tungstenite::Error};

    async fn proxy_reply(fields: &str, tail: &[u8]) -> Result<BoxedIo> {
        use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
        let (mut front, client) = tokio::io::duplex(4096);
        let respond = async {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(front.read_u8().await.unwrap());
            }
            let text = std::str::from_utf8(&request).unwrap();
            let key = text
                .lines()
                .find_map(|s| s.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap();
            let accept = derive_accept_key(key.as_bytes());
            let fields = fields.replace("$key", &accept);
            let mut data = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n{fields}\r\n\r\n"
            )
            .into_bytes();
            data.extend_from_slice(tail);
            front.write_all(&data).await.unwrap();
        };
        let ((), result) = tokio::join!(respond, connect(client, "edge.test", true));
        result
    }

    #[tokio::test]
    async fn proxy_lists_preserve_first_binary_frame_after_upgrade() {
        for field in [
            "Connection: keep-alive,\tuPgRaDe",
            "Connection: keep-alive\r\nConnection: Upgrade",
        ] {
            let reply = format!("{field}\r\nSec-WebSocket-Accept: $key");
            let mut stream = proxy_reply(&reply, &[0x82, 3, 0, 255, 2]).await.unwrap();
            let mut data = [0; 3];
            stream.read_exact(&mut data).await.unwrap();
            assert_eq!(data, [0, 255, 2]);
        }
    }

    #[tokio::test]
    async fn refuses_unsolicited_extensions_subprotocols_and_ambiguous_accept() {
        let valid = "Connection: Upgrade\r\nSec-WebSocket-Accept: $key";
        for extra in [
            "Sec-WebSocket-Extensions: permessage-deflate",
            "Sec-WebSocket-Protocol: unrequested",
            "Sec-WebSocket-Accept: other",
            "Upgrade: other",
        ] {
            assert!(
                proxy_reply(&format!("{valid}\r\n{extra}"), &[])
                    .await
                    .is_err(),
                "{extra}"
            );
        }
        for invalid in [
            "Connection: X-Upgrade\r\nSec-WebSocket-Accept: $key",
            "Connection: Upgrade\r\nSec-WebSocket-Accept: invalid",
            "Connection: Upgrade",
            "Sec-WebSocket-Accept: $key",
        ] {
            assert!(proxy_reply(invalid, &[]).await.is_err());
        }
    }

    #[tokio::test]
    async fn proxy_request_multiple_connection_fields_and_single_nonce() {
        for (fields, ok) in [
            ("Connection: keep-alive\r\nConnection: Upgrade", true),
            ("Connection: keep-alive,\tUpgrade", true),
            ("Connection: keep-alive upgrade", false),
            ("Connection: Upgrade\r\nSec-WebSocket-Key: duplicate", false),
            ("Connection: Upgrade\r\nSec-WebSocket-Version: 12", false),
        ] {
            let (gateway, mut client) = tokio::io::duplex(2048);
            let request = format!("GET {PATH} HTTP/1.1\r\nHost: example.test\r\nUpgrade: websocket\r\n\
                Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{fields}\r\n\r\n");
            client.write_all(request.as_bytes()).await.unwrap();
            client.shutdown().await.unwrap();
            assert_eq!(accept(gateway).await.is_ok(), ok, "{fields}");
        }
    }

    #[tokio::test]
    async fn headers_are_bounded_and_eof_does_not_start_a_session() {
        for data in [
            b"GET /~!frp HTTP/1.1\r\nHost: partial".to_vec(),
            [
                b"GET /~!frp HTTP/1.1\r\nHost: ".as_slice(),
                &vec![b'a'; 65536],
            ]
            .concat(),
        ] {
            let (gateway, mut client) = tokio::io::duplex(data.len());
            client.write_all(&data).await.unwrap();
            client.shutdown().await.unwrap();
            let Err(e) = accept(gateway).await else {
                panic!("accepted incomplete handshake")
            };
            assert!(e.to_string().contains(if data.len() >= 65536 {
                "64 KiB"
            } else {
                "incomplete"
            }));
        }
    }

    #[tokio::test]
    async fn binary_stream_handles_ping_partial_reads_empty_messages_and_close() {
        let (server, client) = tokio::io::duplex(256);
        let server = tokio::spawn(async move {
            let mut bytes = accept(server).await.unwrap();
            let mut byte = [0u8; 1];
            for expected in [0, 255, 1] {
                bytes.read_exact(&mut byte).await.unwrap();
                assert_eq!(byte[0], expected);
            }
            bytes.write_all(&[0xff, 0]).await.unwrap();
            bytes.flush().await.unwrap();
            assert_eq!(bytes.read(&mut byte).await.unwrap(), 0);
        });
        let (mut client, _) = client_async("ws://sample/~!frp", client).await.unwrap();
        client
            .send(Message::Ping(b"check".as_slice().into()))
            .await
            .unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::Pong(b"check".as_slice().into())
        );
        client.send(Message::Binary(Bytes::new())).await.unwrap();
        client
            .send(Message::Binary(Bytes::from_static(&[0, 255, 1])))
            .await
            .unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            Message::Binary(Bytes::from_static(&[255, 0]))
        );
        client.send(Message::Close(None)).await.unwrap();
        assert!(matches!(client.next().await, Some(Ok(Message::Close(_)))));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unrelated_upgrade_path_gets_http_404() {
        let (server, client) = tokio::io::duplex(512);
        let server = tokio::spawn(async move {
            assert!(accept(server).await.is_err());
        });
        assert!(matches!(client_async("ws://sample/other", client).await,
                         Err(Error::Http(r)) if r.status() == StatusCode::NOT_FOUND));
        server.await.unwrap();
    }
}

impl<S: TransportIo> AsyncWrite for ByteStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut ws = Pin::new(&mut self.ws);
        ready!(ws.as_mut().poll_ready(cx)).map_err(io::Error::other)?;
        let len = data.len().min(WRITE_CHUNK);
        ws.start_send(Message::Binary(Bytes::copy_from_slice(&data[..len])))
            .map_err(io::Error::other)?;
        Poll::Ready(Ok(len))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_flush(cx)
            .map_err(io::Error::other)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_close(cx)
            .map_err(io::Error::other)
    }
}

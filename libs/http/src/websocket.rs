//! Binary WebSocket transport with bounded HTTP upgrade and binary messages.
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{Sink, Stream};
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

pub struct Upgrade<'a> {
    pub path: &'a str,
    pub origin: Option<&'a str>,
    pub max_message: usize,
    pub exact_target: bool,
}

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

fn config(max: usize) -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(8 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(128 * 1024)
        .max_frame_size(Some(max))
        .max_message_size(Some(max))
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
        crate::headers::has_token(headers, header::CONNECTION, "upgrade"),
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
    upgrade_request: Upgrade<'_>,
) -> Result<BoxedIo> {
    let scheme = if secure { "wss" } else { "ws" };
    let mut request =
        format!("{scheme}://{authority}{}", upgrade_request.path).into_client_request()?;
    if let Some(origin) = upgrade_request.origin {
        request
            .headers_mut()
            .insert("origin", HeaderValue::from_str(origin)?);
    }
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
    // The client requests neither extensions nor subprotocols. Never enter the
    // binary stream if an intermediary has selected one on our behalf.
    ensure!(
        !headers.contains_key("sec-websocket-extensions"),
        "unexpected WebSocket extension"
    );
    ensure!(
        !headers.contains_key("sec-websocket-protocol"),
        "unexpected WebSocket subprotocol"
    );
    let ws = WebSocketStream::from_partially_read(
        io,
        tail,
        Role::Client,
        Some(config(upgrade_request.max_message)),
    )
    .await;
    Ok(Box::new(ByteStream::new(ws)))
}

pub async fn accept(
    mut io: impl TransportIo + 'static,
    upgrade_request: Upgrade<'_>,
) -> Result<BoxedIo> {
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
    if request.uri().path() != upgrade_request.path
        || (upgrade_request.exact_target
            && (request.uri().query().is_some() || request.uri().authority().is_some()))
    {
        io.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        io.flush().await?;
        anyhow::bail!("unknown WebSocket transport path");
    }
    let mut bytes = Vec::new();
    write_response(&mut bytes, &response)?;
    io.write_all(&bytes).await?;
    io.flush().await?;
    let ws = WebSocketStream::from_raw_socket(
        io,
        Role::Server,
        Some(config(upgrade_request.max_message)),
    )
    .await;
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

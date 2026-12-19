//! frp v0.72.0 handshake settings. Both modes share the bounded binary codec.
use anyhow::Result;
use rfrp_http::websocket::{self, Upgrade};
pub use rfrp_http::websocket::{http1_challenge, BoxedIo, TransportIo};

pub const PATH: &str = "/~!frp";

fn settings(origin: Option<&str>) -> Upgrade<'_> {
    Upgrade {
        path: PATH,
        origin,
        max_message: 8 * 1024 * 1024,
        exact_target: false,
    }
}

pub async fn connect(
    io: impl TransportIo + 'static,
    authority: &str,
    secure: bool,
) -> Result<BoxedIo> {
    let origin = format!("http://{authority}");
    websocket::connect(io, authority, secure, settings(Some(&origin))).await
}

pub async fn accept(io: impl TransportIo + 'static) -> Result<BoxedIo> {
    websocket::accept(io, settings(None)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::{http::StatusCode, Bytes, Message};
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

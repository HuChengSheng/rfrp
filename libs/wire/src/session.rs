//! Negotiated application framing on frp control, work and Visitor connections.
mod record;
mod udp;
pub use udp::UdpMessage;

use crate::{
    v1, Datagram, Frame, CLIENT_HELLO, MAX_FRAME_PAYLOAD, MESSAGE, SERVER_HELLO, V2_MAGIC,
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use rand::{rngs::OsRng, RngCore};
use record::{Algorithm, Direction};
use serde_json::{json, Value};

/// Local resource limits shared by the two compatibility adapters. A login
/// stream, provider work streams and visitor streams can share one connection.
pub mod capacity {
    pub const ACTIVE_WORK: usize = 128;
    pub const ACTIVE_VISITORS: usize = 128;
    pub const EXTRA_IDLE: usize = 10;
    const BASE_MUX: usize = 512;
    pub const MAX_PREWARM: usize = BASE_MUX - 1 - ACTIVE_WORK - EXTRA_IDLE;

    pub fn work_tasks(requested: usize) -> usize {
        // Keep the previous limit for small pools and bound even an oversized
        // server configuration before adding any reservations.
        256.max(requested.min(MAX_PREWARM) + ACTIVE_WORK + EXTRA_IDLE)
    }

    pub fn mux_streams(requested: usize) -> usize {
        BASE_MUX.max(1 + work_tasks(requested) + ACTIVE_VISITORS)
    }
}

// The v2 IDs 1..18 identify the same typed JSON bodies as these v1 tags.
const KINDS: &[u8] = b"o1p2cwrsv3h4uinm56";

// Private, opt-in rfrp control message. Never reuse a frp message ID or
// insert a diagnostic prefix in a work stream carrying application bytes.
pub const BACKEND_REPORT: u8 = 0xf1;
const BACKEND_REPORT_V2: u16 = 0xff01;

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DialFailure {
    Refused,
    Timeout,
    Unreachable,
    ConnectFailed,
    ResolveFailed,
    BindFailed,
    SendFailed,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialOutcome {
    Connected(std::net::SocketAddr),
    DatagramSent(std::net::SocketAddr),
    Failed(DialFailure),
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendReport {
    pub ticket: String,
    pub outcome: DialOutcome,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Format {
    #[default]
    V1,
    V2Json,
    V2Binary,
}

impl Format {
    pub fn version(self) -> &'static str {
        if self == Self::V1 {
            "v1"
        } else {
            "v2"
        }
    }
    pub fn frame(self, kind: u8, body: Value) -> Result<Vec<u8>> {
        if self == Self::V1 {
            return v1::frame(kind, body);
        }
        let frame = if kind == b'u' && self == Self::V2Binary {
            Datagram::from_json(&body)?.to_frame()?
        } else {
            let id = if kind == BACKEND_REPORT {
                BACKEND_REPORT_V2
            } else {
                KINDS.iter().position(|k| *k == kind).context("unknown frp message type")? as u16 + 1
            };
            let mut payload = id.to_be_bytes().to_vec();
            serde_json::to_writer(&mut payload, &body)?;
            Frame {
                kind: MESSAGE,
                payload,
            }
        };
        let mut data = Vec::with_capacity(frame.payload.len() + 8);
        frame.write(&mut data)?;
        Ok(data)
    }
    fn decode(self, frame: Frame) -> Result<(u8, Value)> {
        ensure!(
            frame.kind == MESSAGE && frame.payload.len() >= 2,
            "expected a v2 message frame"
        );
        let id = u16::from_be_bytes(frame.payload[..2].try_into()?) as usize;
        if id == usize::from(BACKEND_REPORT_V2) {
            return Ok((BACKEND_REPORT, serde_json::from_slice(&frame.payload[2..])?));
        }
        if id == 19 && self == Self::V2Binary {
            let d = Datagram::from_frame(&frame)?;
            return Ok((b'u', d.to_json()));
        }
        let kind = id
            .checked_sub(1)
            .and_then(|i| KINDS.get(i))
            .context("unknown v2 message type")?;
        ensure!(
            *kind != b'u' || self != Self::V2Binary,
            "expected binary-v1 UDP packet"
        );
        Ok((*kind, serde_json::from_slice(&frame.payload[2..])?))
    }
    pub async fn send(
        self,
        stream: &mut (impl AsyncWrite + Unpin),
        kind: u8,
        body: Value,
    ) -> Result<()> {
        stream.write_all(&self.frame(kind, body)?).await?;
        stream.flush().await?;
        Ok(())
    }
    pub async fn receive(self, stream: &mut (impl AsyncRead + Unpin)) -> Result<(u8, Value)> {
        if self == Self::V1 {
            return v1::receive(stream).await;
        }
        self.decode(read_frame(stream).await?)
    }
    pub async fn open(
        self,
        stream: &mut (impl AsyncWrite + Unpin),
        kind: u8,
        body: Value,
    ) -> Result<()> {
        if self != Self::V1 {
            stream.write_all(V2_MAGIC).await?;
        }
        self.send(stream, kind, body).await
    }
}

async fn read_frame(io: &mut (impl AsyncRead + Unpin)) -> Result<Frame> {
    let mut header = [0; 8];
    io.read_exact(&mut header).await?;
    let (kind, size) = Frame::header_fields(header)?;
    let mut payload = vec![0; size];
    io.read_exact(&mut payload).await?;
    Ok(Frame { kind, payload })
}

async fn write_hello(io: &mut (impl AsyncWrite + Unpin), kind: u16, payload: &[u8]) -> Result<()> {
    ensure!(payload.len() <= MAX_FRAME_PAYLOAD, "oversized hello");
    let frame = Frame {
        kind,
        payload: payload.to_vec(),
    };
    let mut bytes = Vec::new();
    frame.write(&mut bytes)?;
    io.write_all(&bytes).await?;
    io.flush().await?;
    Ok(())
}

fn random() -> String {
    let mut random = [0; 32];
    OsRng.fill_bytes(&mut random);
    STANDARD.encode(random)
}

fn check_random(v: &Value) -> Result<()> {
    ensure!(
        STANDARD
            .decode(v.as_str().context("missing hello random")?)?
            .len()
            == 32,
        "invalid hello random size"
    );
    Ok(())
}

fn offered(list: &Value, value: &str) -> bool {
    list.as_array()
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(value)))
}

pub type Control<S> = (Reader<ReadHalf<S>>, Writer<WriteHalf<S>>);

pub struct Negotiation {
    pub format: Format,
    crypto: Option<(Algorithm, [u8; 32])>,
}

impl Negotiation {
    pub fn algorithm(&self) -> Option<&'static str> {
        self.crypto.as_ref().map(|(algorithm, _)| algorithm.name())
    }
    fn initial(format: Format) -> Self {
        Self {
            format,
            crypto: None,
        }
    }
    pub fn control<S: AsyncRead + AsyncWrite + Unpin>(
        self,
        io: S,
        key: &[u8],
        client: bool,
    ) -> Result<Control<S>> {
        if self.format == Format::V1 {
            let (r, w) = v1::control(io, key);
            return Ok((Reader::Legacy(r), Writer::Legacy(w)));
        }
        let (alg, hash) = self.crypto.context("v2 login requires ClientHello")?;
        let (up, down) = (
            Direction::new(alg, key, &hash, "client-to-server")?,
            Direction::new(alg, key, &hash, "server-to-client")?,
        );
        let (read, write) = if client { (down, up) } else { (up, down) };
        let (r, w) = io.split();
        Ok((
            Reader::Protected(record::Reader::new(r, read)),
            Writer::Protected(record::Writer::new(w, write)),
        ))
    }
}

#[expect(clippy::large_enum_variant, reason = "Keep the v1 cipher state inline for the lifetime of the control reader")]
pub enum Reader<R> {
    Legacy(v1::ControlReader<R>),
    Protected(record::Reader<R>),
}
#[expect(clippy::large_enum_variant, reason = "Keep the v1 cipher state inline for the lifetime of the control writer")]
pub enum Writer<W> {
    Legacy(v1::ControlWriter<W>),
    Protected(record::Writer<W>),
}
impl<R: AsyncRead + Unpin> Reader<R> {
    pub async fn receive(&mut self) -> Result<(u8, Value)> {
        match self {
            Self::Legacy(r) => r.receive().await,
            Self::Protected(r) => Format::V2Json.decode(r.frame().await?),
        }
    }
}
impl<W: AsyncWrite + Unpin> Writer<W> {
    pub async fn send(&mut self, kind: u8, msg: Value) -> Result<()> {
        match self {
            Self::Legacy(w) => w.send(kind, msg).await,
            Self::Protected(w) => w.write(&Format::V2Json.frame(kind, msg)?).await,
        }
    }
}

pub async fn client_login<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    mode: Format,
    bootstrap: Value,
    login: Value,
) -> Result<(Negotiation, Value)> {
    let mut negotiation = Negotiation::initial(mode);
    if mode != Format::V1 {
        io.write_all(V2_MAGIC).await?;
        let hello = serde_json::to_vec(&json!({"bootstrap":bootstrap, "capabilities":{
            "message":{"codecs":["json"],"udpPacketCodecs":["binary-v1"]},
            "crypto":{"algorithms":Algorithm::preferred(),"clientRandom":random()}}}))?;
        write_hello(io, CLIENT_HELLO, &hello).await?;
        mode.send(io, b'o', login).await?;
        let response = read_frame(io).await?;
        ensure!(response.kind == SERVER_HELLO, "expected ServerHello");
        let msg: Value = serde_json::from_slice(&response.payload)?;
        ensure!(
            msg["error"].as_str().unwrap_or("").is_empty(),
            "ServerHello refused: {}",
            msg["error"]
        );
        let selected = &msg["selected"];
        ensure!(
            selected["message"]["codec"] == "json",
            "unsupported selected message codec"
        );
        negotiation.format = match selected["message"].get("udpPacketCodec") {
            None => Format::V2Json,
            Some(v) if v == "" => Format::V2Json,
            Some(v) if v == "binary-v1" => Format::V2Binary,
            _ => bail!("unsupported UDP codec"),
        };
        check_random(&selected["crypto"]["serverRandom"])?;
        let alg = Algorithm::parse(selected["crypto"]["algorithm"].as_str().unwrap_or(""))
            .context("unsupported selected AEAD")?;
        negotiation.crypto = Some((alg, crate::hello_transcript(&hello, &response.payload)));
    } else {
        mode.send(io, b'o', login).await?;
    }
    let (kind, reply) = mode.receive(io).await?;
    ensure!(kind == b'1', "expected LoginResp");
    Ok((negotiation, reply))
}

pub struct First {
    pub negotiation: Negotiation,
    pub kind: u8,
    pub body: Value,
}

pub async fn first<S: AsyncRead + AsyncWrite + Unpin>(io: &mut S) -> Result<First> {
    let mut prefix = [0; 1];
    io.read_exact(&mut prefix).await?;
    if prefix[0] != V2_MAGIC[0] {
        let (kind, body) = v1::receive(&mut (&prefix[..]).chain(io)).await?;
        return Ok(First {
            negotiation: Negotiation::initial(Format::V1),
            kind,
            body,
        });
    }
    let mut rest = [0; 6];
    io.read_exact(&mut rest).await?;
    ensure!(rest == V2_MAGIC[1..], "invalid v2 magic");
    let mut frame = read_frame(io).await?;
    let mut negotiation = Negotiation::initial(Format::V2Json);
    if frame.kind == CLIENT_HELLO {
        let client: Value = serde_json::from_slice(&frame.payload)?;
        let caps = &client["capabilities"];
        let selection = (|| -> Result<Algorithm> {
            ensure!(
                offered(&caps["message"]["codecs"], "json"),
                "unsupported message codec"
            );
            check_random(&caps["crypto"]["clientRandom"])?;
            caps["crypto"]["algorithms"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| Algorithm::parse(v.as_str()?))
                .next()
                .context("no supported AEAD algorithm")
        })();
        let alg = match selection {
            Ok(alg) => alg,
            Err(err) => {
                write_hello(
                    io,
                    SERVER_HELLO,
                    &serde_json::to_vec(&json!({"error":err.to_string()}))?,
                )
                .await?;
                return Err(err);
            }
        };
        let mut message = json!({"codec":"json"});
        if offered(&caps["message"]["udpPacketCodecs"], "binary-v1") {
            message["udpPacketCodec"] = "binary-v1".into();
            negotiation.format = Format::V2Binary;
        }
        let hello = serde_json::to_vec(&json!({"selected":{"message":message,
            "crypto":{"algorithm":alg.name(),"serverRandom":random()}}}))?;
        negotiation.crypto = Some((alg, crate::hello_transcript(&frame.payload, &hello)));
        write_hello(io, SERVER_HELLO, &hello).await?;
        frame = read_frame(io).await?;
    }
    let (kind, body) = negotiation.format.decode(frame)?;
    ensure!(
        (kind == b'o') == negotiation.crypto.is_some(),
        "v2 ClientHello must accompany only Login"
    );
    Ok(First {
        negotiation,
        kind,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{executor::block_on, io::Cursor};

    #[test]
    fn backend_reports_have_a_distinct_extension_tag() {
        let report = json!({"ticket":"abc","outcome":{"failed":"timeout"}});
        for format in [Format::V1, Format::V2Json, Format::V2Binary] {
            let data = format.frame(BACKEND_REPORT, report.clone()).unwrap();
            if format != Format::V1 {
                assert_eq!(&data[8..10], &BACKEND_REPORT_V2.to_be_bytes());
                assert_eq!(&format.frame(b's', json!({})).unwrap()[8..10], &8u16.to_be_bytes());
            }
            let decoded = block_on(format.receive(&mut &data[..])).unwrap();
            assert_eq!(decoded, (BACKEND_REPORT, report.clone()));
        }
    }

    #[test]
    fn both_wire_versions_are_detected_without_consuming_work_payload() {
        for format in [Format::V1, Format::V2Json] {
            let mut stream = Cursor::new(Vec::new());
            block_on(format.open(&mut stream, b'w', json!({"run_id":"test"}))).unwrap();
            let boundary = stream.position();
            stream.get_mut().extend_from_slice(b"following bytes");
            stream.set_position(0);
            let received = block_on(first(&mut stream)).unwrap();
            assert_eq!(received.kind, b'w');
            assert_eq!(received.body["run_id"], "test");
            assert_eq!(received.negotiation.format, format);
            assert_eq!(stream.position(), boundary);
        }
    }

    #[test]
    fn v2_login_requires_hello_and_binary_format_preserves_both_endpoints() {
        let mut io = Cursor::new(Vec::new());
        block_on(Format::V2Json.open(&mut io, b'o', json!({}))).unwrap();
        io.set_position(0);
        assert!(block_on(first(&mut io)).is_err());

        let msg = json!({"l":{"IP":"127.0.0.1","Port":1234,"Zone":""},
                         "r":{"IP":"fe80::1","Port":5678,"Zone":"eth0"}, "c":"AP8="});
        let encoded = Format::V2Binary.frame(b'u', msg.clone()).unwrap();
        let decoded = block_on(Format::V2Binary.receive(&mut &encoded[..])).unwrap();
        assert_eq!(decoded, (b'u', msg));
        assert!(block_on(Format::V2Json.receive(&mut &encoded[..])).is_err());
    }
}

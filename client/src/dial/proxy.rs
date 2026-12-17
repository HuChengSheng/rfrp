mod ntlm;

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use frp_wire::websocket::BoxedIo;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{
    body::Bytes,
    header::{HeaderValue, HOST, PROXY_AUTHORIZATION, USER_AGENT},
    Request, StatusCode,
};
use hyper_util::rt::TokioIo;
use percent_encoding::percent_decode_str;
use std::{net::IpAddr, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::{rustls::pki_types::ServerName, TlsConnector};

enum Protocol {
    Http(Option<TlsConnector>),
    Ntlm,
    Socks5,
}

pub struct Proxy {
    pub(super) host: String,
    pub(super) port: u16,
    protocol: Protocol,
    credentials: Option<(Vec<u8>, Vec<u8>)>,
}

impl Proxy {
    pub fn resolve(configured: Option<String>) -> Result<Option<Self>> {
        let raw = match configured.filter(|s| !s.is_empty()) {
            Some(value) => value,
            None => match std::env::var("http_proxy") {
                Ok(value) => value,
                Err(std::env::VarError::NotPresent) => return Ok(None),
                Err(_) => bail!("http_proxy must be UTF-8"),
            },
        };
        if raw.is_empty() {
            return Ok(None);
        }
        ensure!(
            raw.len() <= 8192 && !raw.chars().any(char::is_control),
            "invalid transport.proxyURL"
        );
        // Url normalizes away explicit default ports. Check the original
        // authority first, since frp dials the configured host:port verbatim.
        let authority = raw
            .split_once("://")
            .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
            .context("invalid transport.proxyURL")?;
        ensure!(!authority.contains('\\'), "invalid transport.proxyURL");
        let (userinfo, endpoint) = match authority.rsplit_once('@') {
            Some((info, host)) => (Some(info), host),
            None => (None, authority),
        };
        if let Some(info) = userinfo {
            ensure!(
                info.split('%').skip(1).all(|part| part
                    .as_bytes()
                    .get(..2)
                    .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))),
                "invalid transport.proxyURL credential encoding"
            );
        }
        let port = endpoint
            .parse::<hyper::http::uri::Authority>()
            .ok()
            .and_then(|addr| addr.port_u16())
            .filter(|p| *p > 0)
            .context("transport.proxyURL requires a host and port")?;
        let url =
            reqwest::Url::parse(&raw).map_err(|_| anyhow::anyhow!("invalid transport.proxyURL"))?;
        let host = url
            .host_str()
            .context("transport.proxyURL requires a host")?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let credentials = userinfo.map(|info| {
            let (user, password) = info.split_once(':').unwrap_or((info, ""));
            (
                percent_decode_str(user).collect::<Vec<_>>(),
                percent_decode_str(password).collect::<Vec<_>>(),
            )
        });
        let protocol = match url.scheme() {
            "http" => Protocol::Http(None),
            "https" => Protocol::Http(Some(TlsConnector::from(Arc::new(
                rfrp_native::tls::forward_proxy_trust(),
            )))),
            "ntlm" => Protocol::Ntlm,
            "socks5" => {
                if let Some((user, password)) = &credentials {
                    ensure!(
                        (1..=255).contains(&user.len()) && password.len() <= 255,
                        "invalid SOCKS5 credential length in transport.proxyURL"
                    );
                }
                Protocol::Socks5
            }
            _ => bail!("transport.proxyURL requires http, https, ntlm or socks5"),
        };
        Ok(Some(Self {
            host,
            port,
            protocol,
            credentials,
        }))
    }

    pub(super) async fn tunnel(
        &self,
        mut socket: BoxedIo,
        host: &str,
        port: u16,
    ) -> Result<BoxedIo> {
        match &self.protocol {
            Protocol::Http(tls) => {
                if let Some(connector) = tls {
                    let name = ServerName::try_from(self.host.clone())
                        .context("invalid HTTPS proxy host")?;
                    socket = Box::new(
                        connector
                            .connect(name, socket)
                            .await
                            .context("HTTPS proxy handshake")?,
                    );
                }
                self.http(socket, host, port).await
            }
            Protocol::Ntlm => self.http(socket, host, port).await,
            Protocol::Socks5 => {
                self.socks5(&mut socket, host, port).await?;
                Ok(socket)
            }
        }
    }

    async fn http(&self, socket: BoxedIo, host: &str, port: u16) -> Result<BoxedIo> {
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
                .header(USER_AGENT, "Mozilla/5.0");
            if let Some(mut value) = authorization {
                value.set_sensitive(true);
                builder = builder.header(PROXY_AUTHORIZATION, value);
            }
            builder.body(Empty::<Bytes>::new())
        };
        let ntlm = matches!(self.protocol, Protocol::Ntlm);
        let initial = match &self.credentials {
            None => None,
            Some(_) if ntlm => Some(ntlm::negotiate()?),
            Some((user, password)) => {
                let credentials = [user.as_slice(), b":", password.as_slice()].concat();
                Some(HeaderValue::from_str(&format!("Basic {}", STANDARD.encode(credentials)))?)
            }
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
            if ntlm && response.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
                let (user, password) = self.credentials.as_ref().context("NTLM proxy requires credentials")?;
                let authorization = ntlm::authenticate(response.headers(), user, password)?;
                // Keep the challenge and the single retry on this physical connection.
                Limited::new(response.into_body(), 64 * 1024)
                    .collect()
                    .await
                    .map_err(|_| anyhow::anyhow!("invalid or oversized NTLM proxy response body"))?;
                sender.ready().await.context("NTLM proxy connection closed")?;
                response = sender.send_request(request(Some(authorization))?)
                    .await.context("NTLM proxy CONNECT")?;
            }
            ensure!(
                response.status() == StatusCode::OK,
                "HTTP proxy CONNECT refused with status {}",
                response.status().as_u16()
            );
            Ok::<_, anyhow::Error>(hyper::upgrade::on(response).await?)
        };
        let (upgraded, ()) = tokio::try_join!(handshake, async {
            driver.with_upgrades().await.context("HTTP proxy protocol")
        })?;
        Ok(Box::new(TokioIo::new(upgraded)))
    }

    async fn socks5(&self, socket: &mut BoxedIo, host: &str, port: u16) -> Result<()> {
        let methods: &[u8] = if self.credentials.is_some() {
            &[5, 2, 0, 2]
        } else {
            &[5, 1, 0]
        };
        socket.write_all(methods).await?;
        socket.flush().await?;
        let mut reply = [0; 2];
        socket.read_exact(&mut reply).await?;
        match reply {
            [5, 0] => {}
            [5, 2] => {
                let (user, password) = self
                    .credentials
                    .as_ref()
                    .context("SOCKS5 proxy requires credentials")?;
                let mut auth = vec![1, user.len() as u8];
                auth.extend(user);
                auth.push(password.len() as u8);
                auth.extend(password);
                socket.write_all(&auth).await?;
                socket.flush().await?;
                socket.read_exact(&mut reply).await?;
                ensure!(reply == [1, 0], "SOCKS5 authentication rejected");
            }
            _ => bail!("SOCKS5 method negotiation rejected"),
        }
        let mut request = vec![5, 1, 0];
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => {
                request.push(1);
                request.extend(ip.octets());
            }
            Ok(IpAddr::V6(ip)) => {
                request.push(4);
                request.extend(ip.octets());
            }
            Err(_) => {
                ensure!(
                    (1..=255).contains(&host.len()),
                    "invalid SOCKS5 destination length"
                );
                request.extend([3, host.len() as u8]);
                request.extend(host.as_bytes());
            }
        }
        request.extend(port.to_be_bytes());
        socket.write_all(&request).await?;
        socket.flush().await?;
        let mut header = [0; 4];
        socket.read_exact(&mut header).await?;
        ensure!(header[0] == 5 && header[2] == 0, "invalid SOCKS5 response");
        ensure!(
            header[1] == 0,
            "SOCKS5 CONNECT refused with code {}",
            header[1]
        );
        let len = match header[3] {
            1 => 4,
            3 => socket.read_u8().await? as usize,
            4 => 16,
            _ => bail!("invalid SOCKS5 reply address"),
        };
        let mut bound = [0u8; 257];
        socket.read_exact(&mut bound[..len + 2]).await?;
        Ok(())
    }
}

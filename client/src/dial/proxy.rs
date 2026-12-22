mod ntlm;

use anyhow::{bail, ensure, Context, Result};
use frp_wire::websocket::BoxedIo;
use percent_encoding::percent_decode_str;
use rfrp_http::connect;
use std::sync::Arc;
use tokio_rustls::{rustls::pki_types::ServerName, TlsConnector};
use zeroize::Zeroizing;

enum Protocol {
    Http(Option<TlsConnector>),
    Ntlm,
    Socks5,
}

pub struct Proxy {
    pub(super) host: String,
    pub(super) port: u16,
    protocol: Protocol,
    credentials: Option<(Vec<u8>, Zeroizing<Vec<u8>>)>,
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
                Zeroizing::new(percent_decode_str(password).collect::<Vec<_>>()),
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
                let auth = self
                    .credentials
                    .as_ref()
                    .map(|(user, pass)| (user.as_slice(), pass.as_slice()));
                rfrp_proxy::socks_client::connect(&mut socket, host, port, auth, true).await?;
                Ok(socket)
            }
        }
    }

    async fn http(&self, socket: BoxedIo, host: &str, port: u16) -> Result<BoxedIo> {
        let ntlm = matches!(self.protocol, Protocol::Ntlm);
        let (initial, exchange) = match &self.credentials {
            None => (None, None),
            Some((user, pass)) if ntlm => {
                let (initial, exchange) = ntlm::start(user, pass)?;
                (Some(initial), Some(exchange))
            }
            Some((user, pass)) => (Some(connect::basic(user, pass)?), None),
        };
        let respond = move |headers: &hyper::HeaderMap| {
            ntlm::authenticate(headers, exchange.context("NTLM proxy requires credentials")?)
        };
        connect::tunnel(
            socket,
            host,
            port,
            "Mozilla/5.0",
            initial,
            if ntlm { Some(Box::new(respond)) } else { None },
        )
        .await
    }
}

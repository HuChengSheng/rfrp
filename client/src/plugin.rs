mod tls2raw;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{path::PathBuf, sync::Arc};
use tokio_rustls::{rustls, TlsAcceptor};
use rfrp_http::{Bridge, ForwardedHeaders};

// frpc accepts ":port" as a local bridge. Resolve it once for dialing and
// certificate verification, leaving the source document and HTTP Host intact.
fn bridge_address<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    let Some(service) = value.strip_prefix(':') else { return Ok(value) };
    let port = service.parse::<u16>().ok()
        .filter(|p| *p != 0 && service.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| serde::de::Error::custom("HTTP bridge localAddr requires :1 through :65535"))?;
    Ok(format!("127.0.0.1:{port}"))
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BridgeOptions {
    #[serde(deserialize_with = "bridge_address")]
    local_addr: String,
    #[serde(default, rename = "rfrpBackendHTTP2")]
    backend_http2: bool,
    #[serde(rename = "rfrpBackendCAFile")]
    backend_ca: Option<PathBuf>,
    #[serde(default)]
    host_header_rewrite: String,
    #[serde(default)]
    request_headers: crate::config::HeaderOperations,
}

#[derive(Clone, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum Settings {
    #[serde(rename = "virtual_net")]
    VirtualNet {},
    #[serde(rename = "static_file")]
    StaticFile {
        #[serde(rename = "localPath")]
        local_path: PathBuf,
        #[serde(default, rename = "stripPrefix")]
        prefix: String,
        #[serde(default, rename = "httpUser")]
        user: String,
        #[serde(default, rename = "httpPassword")]
        password: String,
    },
    #[serde(rename = "socks5")]
    Socks5 {
        #[serde(default)]
        username: String,
        #[serde(default)]
        password: String,
    },
    #[serde(rename = "http_proxy")]
    HttpProxy {
        #[serde(default, rename = "httpUser")]
        user: String,
        #[serde(default, rename = "httpPassword")]
        password: String,
        #[serde(rename = "rfrpBackendCAFile")]
        backend_ca: Option<PathBuf>,
    },
    #[serde(rename = "https2http")]
    Https2Http(HttpsOptions),
    #[serde(rename = "https2https")]
    Https2Https(HttpsOptions),
    #[serde(rename = "http2http")]
    Http2Http(BridgeOptions),
    #[serde(rename = "http2https")]
    Http2Https(BridgeOptions),
    #[serde(rename = "unix_domain_socket")]
    UnixDomainSocket {
        #[serde(rename = "unixPath")]
        unix_path: String,
    },
    #[serde(rename = "tls2raw")]
    Tls2Raw {
        #[serde(rename = "localAddr")]
        local_addr: String,
        #[serde(default, rename = "crtPath")]
        crt_path: PathBuf,
        #[serde(default, rename = "keyPath")]
        key_path: PathBuf,
    },
}

#[derive(Clone)]
pub enum Plugin {
    VirtualNet,
    StaticFile(Arc<rfrp_http::StaticFiles>),
    Socks5(Arc<rfrp_proxy::Socks5>),
    HttpProxy(Arc<rfrp_http::ForwardProxy>, bool),
    Https(Arc<HttpsBridge>),
    Http2Http(Arc<Bridge>),
    Http2Https(Arc<Bridge>, bool),
    #[cfg(unix)]
    UnixDomainSocket(String),
    Tls2Raw { local_addr: tls2raw::Endpoint, identity: Arc<VisitorIdentity> },
}

impl Settings {
    pub fn prepare(self, proxy_type: &str, previous: Option<&Plugin>, dns: &crate::dns::Resolver) -> Result<Plugin> {
        ensure!(!matches!(proxy_type, "udp" | "sudp"), "client plugin requires a stream proxy");
        match self {
            Self::VirtualNet {} => {
                ensure!(matches!(proxy_type, "stcp" | "xtcp"), "virtual_net requires a private stream proxy");
                Ok(Plugin::VirtualNet)
            }
            Self::StaticFile { local_path, prefix, user, password } => Ok(Plugin::StaticFile(Arc::new(
                rfrp_http::StaticFiles::frp(local_path, &prefix, &user, &password)?))),
            Self::Socks5 { username, password } => Ok(Plugin::Socks5(Arc::new(
                rfrp_proxy::Socks5::frp_with_resolver(&username, &password, Arc::new(dns.clone()))))),
            Self::HttpProxy { user, password, backend_ca } => {
                let tls = match &backend_ca {
                    Some(path) => origin_tls(false, Some(path))?.0,
                    None => rfrp_native::tls::forward_proxy_trust(),
                };
                Ok(Plugin::HttpProxy(Arc::new(rfrp_http::ForwardProxy::frp_with_resolver(
                    &user, &password, tls, Arc::new(dns.clone()))), backend_ca.is_some()))
            }
            Self::Https2Http(options) => HttpsBridge::prepare(options, false, previous, dns),
            Self::Https2Https(options) => HttpsBridge::prepare(options, true, previous, dns),
            Self::Http2Http(opts) => {
                ensure!(opts.backend_ca.is_none(), "rfrpBackendCAFile requires an HTTPS backend");
                Ok(Plugin::Http2Http(Arc::new(Bridge::with_resolver(
                    &opts.local_addr, &opts.host_header_rewrite, opts.request_headers.set, None,
                    ForwardedHeaders::Remove, opts.backend_http2, dns.bridge_dns())?)))
            }
            Self::Http2Https(opts) => {
                let (tls, verified) = origin_tls(opts.backend_http2, opts.backend_ca.as_deref())?;
                Ok(Plugin::Http2Https(Arc::new(Bridge::with_resolver(
                    &opts.local_addr, &opts.host_header_rewrite, opts.request_headers.set,
                    Some(tls), ForwardedHeaders::PreserveXForwarded, opts.backend_http2, dns.bridge_dns())?), verified))
            }
            Self::UnixDomainSocket { unix_path } => {
                ensure!(!unix_path.is_empty(), "unixPath is required");
                #[cfg(unix)]
                { Ok(Plugin::UnixDomainSocket(unix_path)) }
                #[cfg(not(unix))]
                { anyhow::bail!("unix_domain_socket requires a Unix client") }
            }
            Self::Tls2Raw { local_addr, crt_path, key_path } => {
                let local_addr = tls2raw::Endpoint::parse(&local_addr)?;
                let prior = match previous {
                    Some(Plugin::Tls2Raw { local_addr: addr, identity }) if *addr == local_addr => {
                        Some(identity.as_ref())
                    }
                    _ => None,
                };
                let identity = VisitorIdentity::prepare(&crt_path, &key_path, None, prior)?;
                Ok(Plugin::Tls2Raw { local_addr, identity: Arc::new(identity) })
            }
        }
    }
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HttpsOptions {
    #[serde(deserialize_with = "bridge_address")]
    local_addr: String,
    #[serde(default, rename = "rfrpBackendHTTP2")] backend_http2: bool,
    #[serde(rename = "rfrpBackendCAFile")] backend_ca: Option<PathBuf>,
    #[serde(default)] host_header_rewrite: String,
    #[serde(default)] request_headers: crate::config::HeaderOperations,
    #[serde(default)] crt_path: PathBuf,
    #[serde(default)] key_path: PathBuf,
    #[serde(rename = "enableHTTP2")] enable_http2: Option<bool>,
}

pub struct HttpsBridge {
    options: HttpsOptions,
    dns: crate::dns::Resolver,
    backend_tls: bool,
    verified: bool,
    pub bridge: Arc<Bridge>,
    pub identity: VisitorIdentity,
}

pub struct VisitorIdentity {
    crt_path: PathBuf,
    key_path: PathBuf,
    http2: Option<bool>,
    pub acceptor: TlsAcceptor,
    pub fingerprint: String,
    pub reload_error: Option<String>,
}

impl VisitorIdentity {
    // Publish the acceptor and its fingerprint together. Partial file
    // replacement may reuse the live pair only for the same TLS settings.
    fn prepare(cert: &PathBuf, key: &PathBuf, http2: Option<bool>, previous: Option<&Self>) -> Result<Self> {
        let prior = previous.filter(|old| {
            old.crt_path == *cert && old.key_path == *key && old.http2 == http2
        });
        let (acceptor, fingerprint, reload_error) = match prior {
            Some(old) if cert.as_os_str().is_empty() && key.as_os_str().is_empty() => {
                (old.acceptor.clone(), old.fingerprint.clone(), None)
            }
            _ => match visitor_tls(cert, key, http2) {
                Ok((acceptor, fingerprint)) => (acceptor, fingerprint, None),
                Err(err) => match prior {
                    Some(old) => (old.acceptor.clone(), old.fingerprint.clone(), Some(err.to_string())),
                    None => return Err(err),
                },
            },
        };
        Ok(Self { crt_path: cert.clone(), key_path: key.clone(), http2, acceptor, fingerprint, reload_error })
    }
}

fn origin_tls(h2: bool, ca: Option<&std::path::Path>) -> Result<(rustls::ClientConfig, bool)> {
    if h2 || ca.is_some() {
        ensure!(!ca.is_some_and(|path| path.as_os_str().is_empty()), "empty rfrpBackendCAFile");
        Ok((rfrp_native::tls::https_backend(ca)?, true))
    } else {
        Ok((crate::tls::frp_compat_tls_client(), false))
    }
}

impl HttpsBridge {
    pub fn name(&self) -> &'static str {
        if self.backend_tls { "https2https" } else { "https2http" }
    }

    fn prepare(options: HttpsOptions, backend_tls: bool, previous: Option<&Plugin>,
               dns: &crate::dns::Resolver) -> Result<Plugin> {
        ensure!(backend_tls || options.backend_ca.is_none(), "rfrpBackendCAFile requires an HTTPS backend");
        let previous = match previous {
            Some(Plugin::Https(old)) => Some(old),
            _ => None,
        };
        // Re-read configured roots even if their path has not changed.
        let previous_backend = previous.filter(|old| old.dns.same_server(dns) && old.backend_tls == backend_tls &&
            !old.verified && old.options.backend_http2 == options.backend_http2 && options.backend_ca.is_none() &&
            old.options.local_addr == options.local_addr && old.options.host_header_rewrite == options.host_header_rewrite &&
            old.options.request_headers == options.request_headers);
        let (bridge, verified) = match previous_backend {
            Some(old) => (old.bridge.clone(), old.verified),
            None => {
                let (tls, verified) = if backend_tls {
                    let (tls, verified) = origin_tls(options.backend_http2, options.backend_ca.as_deref())?;
                    (Some(tls), verified)
                } else { (None, false) };
                (Arc::new(Bridge::with_resolver(&options.local_addr, &options.host_header_rewrite,
                    options.request_headers.set.clone(), tls, ForwardedHeaders::Remove, options.backend_http2,
                    dns.bridge_dns())?), verified)
            }
        };
        let identity = VisitorIdentity::prepare(&options.crt_path, &options.key_path,
            Some(options.enable_http2.unwrap_or(true)), previous.map(|old| &old.identity))?;
        Ok(Plugin::Https(Arc::new(Self { options, dns: dns.clone(), backend_tls, verified, bridge, identity })))
    }
}

impl Plugin {
    pub fn visitor_identity(&self) -> Option<&VisitorIdentity> {
        match self {
            Self::Https(front) => Some(&front.identity),
            Self::Tls2Raw { identity, .. } => Some(identity),
            _ => None,
        }
    }

    pub fn unverified_backend(&self) -> Option<&'static str> {
        match self {
            Self::Https(front) if front.backend_tls && !front.verified => Some(front.name()),
            Self::Http2Https(_, false) => Some("http2https"),
            _ => None,
        }
    }

    pub fn backend_http2(&self) -> bool {
        match self {
            Self::Http2Http(bridge) | Self::Http2Https(bridge, _) => bridge.backend_http2(),
            Self::Https(front) => front.bridge.backend_http2(),
            _ => false,
        }
    }

    #[cfg(feature = "standalone")]
    pub fn backend_h2c(&self) -> bool {
        self.backend_http2() && match self {
            Self::Http2Http(_) => true,
            Self::Https(front) => !front.backend_tls,
            _ => false,
        }
    }
}

fn visitor_tls(cert: &std::path::Path, key: &std::path::Path, http2: Option<bool>) -> Result<(TlsAcceptor, String)> {
    let (certs, key) = match (cert.as_os_str().is_empty(), key.as_os_str().is_empty()) {
        (false, false) => (
            rfrp_native::tls::certificates(cert).context("loading visitor crtPath")?,
            rfrp_native::tls::private_key(key).context("loading visitor keyPath")?,
        ),
        (true, true) => {
            let pair = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(pair.key_pair.serialize_der());
            (vec![pair.cert.der().clone()], key.into())
        }
        _ => anyhow::bail!("configure both crtPath and keyPath"),
    };
    rfrp_native::tls::visitor_acceptor(certs, key, http2)
}

#[cfg(unix)]
pub async fn connect_unix(unix_path: &str) -> Result<tokio::net::UnixStream> {
    use tokio::net::UnixStream;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(name) = unix_path.strip_prefix('@') {
        #[cfg(target_os = "android")]
        use std::os::android::net::SocketAddrExt;
        #[cfg(target_os = "linux")]
        use std::os::linux::net::SocketAddrExt;

        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
        return UnixStream::connect_addr(&addr.into()).await
            .with_context(|| format!("connect to abstract Unix socket {unix_path:?}"));
    }
    UnixStream::connect(unix_path).await
        .with_context(|| format!("connect to Unix socket {unix_path:?}"))
}

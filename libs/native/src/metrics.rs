//! Independent monitoring listener. No administration handlers are installed here.
mod cpu;
mod runtime;
pub use runtime::RuntimeSnapshot;
pub use runtime::{AsyncLock, LockStats, RegistryLock};
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod symbol;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use http_body_util::Full;
use hyper::{body::{Bytes, Incoming}, header, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rfrp_proxy::Credentials;
use serde::Deserialize;
use std::{convert::Infallible, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite}, net::TcpListener, task::JoinSet, time::timeout};
use tokio_rustls::TlsAcceptor;

pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

#[derive(Default, Deserialize)]
#[serde(default, rename_all="camelCase", deny_unknown_fields)]
pub struct Config {
    addr: String,
    pub port: u16,
    user: String,
    password: String,
    pprof_enable: bool,
    tls: Option<Tls>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all="camelCase", deny_unknown_fields)]
struct Tls {
    cert_file: PathBuf,
    key_file: PathBuf,
    use_system_ca: bool,
    #[serde(rename="trustedCaFile")] _trusted_ca_file: PathBuf,
    #[serde(rename="serverName")] _server_name: String,
}

impl Config {
    fn host(&self) -> &str {
        if self.addr.is_empty() || self.addr.eq_ignore_ascii_case("localhost") { "127.0.0.1" } else { &self.addr }
    }
    pub fn validate(&self, management_host: &str, management_port: u16) -> Result<()> {
        if let Some(tls) = &self.tls {
            ensure!(!tls.use_system_ca, "metricsServer.tls.useSystemCa is only supported in frpc transport.tls");
            ensure!(!tls.cert_file.as_os_str().is_empty() && !tls.key_file.as_os_str().is_empty(),
                    "metricsServer.tls requires certFile and keyFile");
        }
        ensure!(self.port == 0 || self.port != management_port || self.host() != management_host,
                "metricsServer.addr:port conflicts with webServer.addr:port");
        ensure!(self.port == 0 || !self.user.contains(':'), "invalid metricsServer Basic authentication username");
        Ok(())
    }
    pub fn acceptor(&self) -> Result<Option<TlsAcceptor>> {
        Ok(self.identity()?.map(|(tls, _)| tls))
    }
    fn identity(&self) -> Result<Option<(TlsAcceptor, crate::tls::Certificate)>> {
        let Some(tls) = self.tls.as_ref().filter(|_| self.port > 0) else { return Ok(None) };
        let cert = crate::tls::certificates(&tls.cert_file).context("loading metricsServer.tls.certFile")?;
        let active = crate::tls::Certificate::from_chain(&cert, false)?;
        let key = crate::tls::private_key(&tls.key_file).context("loading metricsServer.tls.keyFile")?;
        let (acceptor, _) = crate::tls::visitor_acceptor(cert,key,Some(false)).context("invalid monitoring TLS identity")?;
        Ok(Some((acceptor, active)))
    }
    pub async fn bind(&self) -> Result<Option<Listener>> {
        if self.port == 0 { return Ok(None); }
        let (tls, certificate) = self.identity()?.unzip();
        let tcp = TcpListener::bind((self.host(),self.port)).await.context("bind metricsServer")?;
        Ok(Some(Listener { tcp, tls, certificate, credentials:Credentials::configured(&self.user,&self.password).map(Arc::new),
                           profiles:self.pprof_enable }))
    }
}

pub struct Listener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
    certificate: Option<crate::tls::Certificate>,
    credentials: Option<Arc<Credentials>>,
    profiles: bool,
}

impl Listener {
    /// Native scrapes are anonymous, always local, and never expose profiles.
    pub async fn loopback(addr: SocketAddr) -> std::io::Result<Self> {
        if !addr.ip().is_loopback() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "expected loopback IP"));
        }
        Ok(Self { tcp: TcpListener::bind(addr).await?, tls: None, certificate: None,
            credentials: None, profiles: false })
    }

    pub fn certificate(&self) -> Option<&crate::tls::Certificate> {
        self.certificate.as_ref()
    }
}

pub fn process_metrics(binary: &'static str, version: &'static str) -> String {
    let mut out = format!("# HELP rfrp_build_info Running rfrp binary and version.\n# TYPE rfrp_build_info gauge\nrfrp_build_info{{binary=\"{binary}\",version=\"{version}\"}} 1\n");
    runtime::append(&mut out);
    #[cfg(target_os="linux")]
    let out = {
        use std::fmt::Write;
        let mut out = out;
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                let (key,help,scale) = match line.split_whitespace().next() {
                    Some("VmRSS:") => ("process_resident_memory_bytes","Resident memory size in bytes.",1024),
                    Some("VmSize:") => ("process_virtual_memory_bytes","Virtual memory size in bytes.",1024),
                    Some("Threads:") => ("process_threads","Number of OS threads in the process.",1),
                    _ => continue,
                };
                if let Some(value) = line.split_whitespace().nth(1).and_then(|n| n.parse::<u64>().ok()) {
                    writeln!(out,"# HELP {key} {help}\n# TYPE {key} gauge\n{key} {}",value.saturating_mul(scale)).unwrap();
                }
            }
        }
        if let Ok(dir) = std::fs::read_dir("/proc/self/fd") {
            writeln!(out,"# HELP process_open_fds Number of open file descriptors.\n# TYPE process_open_fds gauge\nprocess_open_fds {}",dir.count().saturating_sub(1)).unwrap();
        }
        out
    };
    out
}

type Reply = Response<Full<Bytes>>;
fn reply(code: StatusCode, body: impl Into<Bytes>) -> Reply {
    let mut out = Response::new(Full::new(body.into()));
    *out.status_mut() = code;
    out.headers_mut().insert(header::CACHE_CONTROL,header::HeaderValue::from_static("no-store"));
    out
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn profile_error(status: StatusCode, message: &'static str) -> Reply {
    let mut res = reply(status, message);
    res.headers_mut().insert("x-go-pprof", header::HeaderValue::from_static("1"));
    res.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("text/plain; charset=utf-8"));
    res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    res
}

async fn handle<F>(r: Request<Incoming>, credentials: Option<&Credentials>, loopback: Option<SocketAddr>, profiles: bool, render: Arc<F>) -> Result<Reply,Infallible>
where F: Fn() -> Result<String, std::fmt::Error> + Send + Sync + 'static {
    let path = r.uri().path();
    if path == "/healthz" { return Ok(reply(StatusCode::OK,"")); }
    let profile = profiles && matches!(path.strip_prefix("/debug/pprof/"),Some(""|"profile"|"symbol"|"trace"|
        "block"|"goroutine"|"mutex"|"threadcreate"));
    if path != "/metrics" && !profile { return Ok(reply(StatusCode::NOT_FOUND,"404 page not found\n")); }
    if let Some(addr) = loopback.filter(|_| credentials.is_none()) {
        let mut hosts = r.headers().get_all(header::HOST).iter();
        let host = hosts.next().filter(|_| hosts.next().is_none()).and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<hyper::http::uri::Authority>().ok());
        if !host.is_some_and(|h| !h.as_str().contains('@') && (h.host().eq_ignore_ascii_case("localhost") ||
            h.host().trim_matches(['[',']']).parse::<std::net::IpAddr>().ok()==Some(addr.ip()))
            && (h.host().len() == h.as_str().len() || h.port_u16()==Some(addr.port()))) {
            return Ok(reply(StatusCode::FORBIDDEN,"unexpected monitoring host\n"));
        }
    }
    if let Some(expected) = credentials {
        let mut values = r.headers().get_all(header::AUTHORIZATION).iter();
        let valid = values.next().filter(|_| values.next().is_none()).and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once(' ')).filter(|(s,_)| s.eq_ignore_ascii_case("Basic"))
            .and_then(|(_,v)| STANDARD.decode(v).ok()).is_some_and(|b|
                b.iter().position(|c| *c==b':').is_some_and(|i| expected.matches(&b[..i],&b[i+1..])));
        if !valid {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut res = reply(StatusCode::UNAUTHORIZED,"Unauthorized\n");
            res.headers_mut().insert(header::WWW_AUTHENTICATE,header::HeaderValue::from_static("Basic realm=\"Restricted\""));
            return Ok(res);
        }
    }
    if profile {
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if path == "/debug/pprof/symbol" && matches!(*r.method(), Method::GET | Method::POST) {
            return Ok(symbol::lookup(r).await);
        }
        if r.method() != Method::GET { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED,"")); }
        match path {
            "/debug/pprof/profile" => return Ok(cpu::profile(r.uri()).await),
            "/debug/pprof/" if cpu::SUPPORTED => {
                let mut res = reply(StatusCode::OK, "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>rfrp profiles</title><h1>Process profiles</h1><ul><li><a href=\"profile?seconds=30\">Capture 30 seconds of CPU</a></li><li><a href=\"symbol\">Symbol lookup</a></li></ul></html>");
                res.headers_mut().insert(header::CONTENT_TYPE,header::HeaderValue::from_static("text/html; charset=utf-8"));
                res.headers_mut().insert(header::CONTENT_SECURITY_POLICY,header::HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"));
                return Ok(res);
            }
            _ => return Ok(reply(StatusCode::NOT_IMPLEMENTED,"Go runtime profile unavailable on this Rust binary\n")),
        }
    }
    if !matches!(*r.method(), Method::GET | Method::HEAD) { return Ok(reply(StatusCode::METHOD_NOT_ALLOWED,"")); }
    let Ok(Ok(text)) = tokio::task::spawn_blocking(move || render()).await else {
        return Ok(reply(StatusCode::INTERNAL_SERVER_ERROR,"metrics unavailable\n"));
    };
    let mut res = reply(StatusCode::OK,text);
    res.headers_mut().insert(header::CONTENT_TYPE,header::HeaderValue::from_static(CONTENT_TYPE));
    Ok(res)
}

async fn connection<F>(io: impl AsyncRead + AsyncWrite + Unpin, auth: Option<&Credentials>, loopback:Option<SocketAddr>, profiles: bool, render:Arc<F>) -> Result<()>
where F: Fn() -> Result<String, std::fmt::Error> + Send + Sync + 'static {
    let service = hyper::service::service_fn(|r| handle(r,auth,loopback,profiles,render.clone()));
    hyper::server::conn::http1::Builder::new().keep_alive(false).max_buf_size(16*1024)
        .timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(30))
        .serve_connection(TokioIo::new(io),service).await?;
    Ok(())
}

pub async fn serve<F>(listener: Option<Listener>, render:F) -> Result<()>
where F: Fn() -> String + Send + Sync + 'static {
    serve_fallible(listener, move || Ok(render())).await
}

/// Render a complete scrape or return HTTP 500 without publishing partial samples.
pub async fn serve_fallible<F>(listener: Option<Listener>, render:F) -> Result<()>
where F: Fn() -> Result<String, std::fmt::Error> + Send + Sync + 'static {
    let Some(listener) = listener else { return std::future::pending().await };
    let bound = listener.tcp.local_addr()?;
    let loopback = bound.ip().is_loopback().then_some(bound);
    let lag = Arc::new(runtime::SchedulerLag::default());
    let monitor = lag.observe();
    tokio::pin!(monitor);
    let sample = lag.clone();
    let render = Arc::new(move || {
        let mut output = render()?;
        sample.append(&mut output);
        Ok(output)
    });
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut monitor => unreachable!("monitoring timer stopped"),
            accepted = listener.tcp.accept(), if tasks.len() < 32 => {
                let Ok((socket,_)) = accepted else { tokio::time::sleep(Duration::from_millis(100)).await; continue };
                let (tls,auth,profiles,render) = (listener.tls.clone(), listener.credentials.clone(),listener.profiles,render.clone());
                tasks.spawn(async move {
                    let deadline = Duration::from_secs(if profiles { cpu::MAX_SECONDS + 30 } else { 30 });
                    let _ = timeout(deadline,async {
                        match tls {
                            Some(tls) => connection(timeout(Duration::from_secs(30),tls.accept(socket)).await??,auth.as_deref(),loopback,profiles,render).await,
                            None => connection(socket,auth.as_deref(),loopback,profiles,render).await,
                        }
                    }).await;
                });
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn failed_scrape_returns_500_and_does_not_stop_the_listener() {
        let listener = Listener::loopback("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.tcp.local_addr().unwrap();
        let task = tokio::spawn(serve_fallible(Some(listener), || Err(std::fmt::Error)));
        for _ in 0..2 {
            let mut probe = tokio::net::TcpStream::connect(addr).await.unwrap();
            probe.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
            let mut response = String::new();
            timeout(Duration::from_secs(3), probe.read_to_string(&mut response)).await.unwrap().unwrap();
            assert!(response.starts_with("HTTP/1.1 500 "));
            assert!(response.ends_with("\r\n\r\nmetrics unavailable\n"));
        }
        task.abort();
    }

    #[tokio::test]
    async fn native_metrics_cancel_releases_the_port_and_partial_scrapes() {
        assert!(Listener::loopback("0.0.0.0:0".parse().unwrap()).await.is_err());
        let listener = Listener::loopback("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.tcp.local_addr().unwrap();
        let task = tokio::spawn(serve(Some(listener), || "test 1\n".into()));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET /metrics HTTP/1.1\r\n").await.unwrap();
        // A complete request proves the accept loop is already running.
        let mut probe = tokio::net::TcpStream::connect(addr).await.unwrap();
        probe.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(3), probe.read_to_string(&mut response)).await.unwrap().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 ") && response.contains("\r\n\r\ntest 1\n"));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let _bound = TcpListener::bind(addr).await.unwrap();
        let result = timeout(Duration::from_secs(1), client.read_u8()).await.unwrap().unwrap_err();
        assert!(matches!(result.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset));
    }
}

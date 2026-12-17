//! Client management bootstrap and configuration.
mod changes;
mod cli;
mod condition;
mod help;
mod http;
mod store_api;
pub(crate) use cli::command;
use http::{json_reply, reply, store_error, Reply};
mod api_timeout;
mod config_file;
mod directory_status;
mod local_status;
mod definition;
mod paths;
mod store_view;
mod ui;
use crate::config::{Config, Routes};
use anyhow::{anyhow, ensure, Context, Result};
use hyper_util::rt::TokioIo;
use rfrp_config::compat::ConfigOptions;
use serde::Deserialize;
use std::{net::{IpAddr, SocketAddr}, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::{oneshot, watch}, task::JoinSet};
use tokio_rustls::TlsAcceptor;
use frp_wire::websocket::BoxedIo;
use tokio_util::sync::CancellationToken;
use rfrp_native::web_auth::Accounts;
use crate::web_config::WebServer;
use rfrp_http::{DashboardAssets, ManagementBody};
use crate::store::Sources;

impl WebServer {
    pub fn acceptor(&self) -> Result<Option<TlsAcceptor>> {
        let Some(tls) = self.tls.as_ref().filter(|_| self.enabled()) else { return Ok(None) };
        let chain = rfrp_native::tls::certificates(&tls.cert_file).context("loading webServer.tls.certFile")?;
        let key = rfrp_native::tls::private_key(&tls.key_file).context("loading webServer.tls.keyFile")?;
        let (acceptor, _) = rfrp_native::tls::visitor_acceptor(chain, key, Some(false))
            .context("invalid management TLS identity")?;
        Ok(Some(acceptor))
    }

    pub(crate) fn assets(&self) -> Result<Option<DashboardAssets>> {
        if !self.enabled() { return Ok(None); }
        DashboardAssets::open(&self.assets_dir)
    }

    fn management_client(&self) -> Result<rfrp_management::Client> {
        let host = self.bind_host();
        let client = match &self.tls {
            Some(tls) => {
                let ca = (!tls.trusted_ca_file.as_os_str().is_empty()).then_some(tls.trusted_ca_file.as_path());
                let name = if !tls.server_name.is_empty() { tls.server_name.as_str() }
                    else if self.addr.eq_ignore_ascii_case("localhost") { "localhost" }
                    else { match host { "0.0.0.0" => "127.0.0.1", "::" => "::1", _ => host } };
                rfrp_management::Client::https(host, self.port, name, ca)?
            }
            None => rfrp_management::Client::http(host, self.port)?,
        };
        Ok(client.with_auth(&self.user, &self.password)?)
    }
}

fn authority(host: &str, port: u16) -> String {
    if let Ok(ip) = host.parse::<IpAddr>() { SocketAddr::new(ip, port).to_string() } else { format!("{host}:{port}") }
}

#[derive(Deserialize)]
struct Location {
    #[serde(rename = "webServer", default)]
    web: WebServer,
    #[serde(rename = "rfrpLocalStatus")]
    local: Option<bool>,
}

fn management_config(path: &Path, strict: bool, local_only: bool) -> Result<Location> {
    // A read-only diagnostic may run during a broken edit. Never parse
    // templates, load credentials or select a Web endpoint in this mode.
    // The running instance decides whether the IPC listener exists.
    if local_only {
        return Ok(Location { web: WebServer::default(), local: Some(true) });
    }
    let location: Location = rfrp_config::compat::read_root(path, rfrp_config::compat::Role::Client, strict)?;
    location.web.validate()?;
    ensure!(location.local != Some(true) || !location.web.enabled(),
            "rfrpLocalStatus=true requires webServer.port to be disabled");
    Ok(location)
}

fn validate_status(name: Option<&str>, kind: Option<&str>) -> Result<()> {
    ensure!(name != Some(""), "empty status name");
    ensure!(kind.is_none_or(|k| ui::TYPES.contains(&k)), "invalid proxy type. Try 'rfrpc help st'");
    Ok(())
}

struct Endpoint {
    changes: changes::Changes,
    assets: Option<DashboardAssets>,
    stop: CancellationToken,
    status: crate::status::Status,
    auth: Option<Accounts>,
    hosts: Vec<String>,
    loopback_only: bool,
    default_port: u16,
}

struct DrainRequest {
    revision: u64,
    grace: Duration,
    result: oneshot::Sender<crate::DrainOutcome>,
}

pub async fn start(config: &mut Config, file: Option<(PathBuf, ConfigOptions)>, updates: &watch::Sender<Arc<Routes>>,
                   sources: Option<Sources>, stop: CancellationToken,
                   locks: Arc<rfrp_native::metrics::LockStats>) -> Result<JoinSet<()>> {
    let mut owner = JoinSet::new();
    let web = &config.web_server;
    if web.port == 0 {
        if let Some((file, _)) = file.filter(|_| config.rfrp_local_status != Some(false)) {
            #[cfg(any(unix, windows))]
            match local_status::bind(&file).await {
                Ok(listener) => {
                    config.status = crate::status::Status::observed().0;
                    let status = config.status.clone();
                    let log = config.log.clone();
                    owner.spawn(async move {
                        tokio::select! {
                            _ = stop.cancelled() => {}
                            result = local_status::serve(listener, status) => {
                                if let Err(err) = result {
                                    log.warn(format_args!("local frp status ended: {err:#}"));
                                }
                            }
                        }
                    });
                }
                // Never let two running clients resolve to the same query endpoint.
                Err(err) if config.rfrp_local_status == Some(true)
                    || err.is::<rfrp_native::local::InstanceInUse>() => return Err(err),
                Err(err) => config.log.warn(format_args!("local frp status unavailable: {err:#}")),
            }
            #[cfg(not(any(unix, windows)))]
            ensure!(config.rfrp_local_status.is_none(), "local status for {} requires Unix or Windows", file.display());
        }
        return Ok(owner);
    }
    let (file, options) = file.ok_or_else(|| anyhow!("reload requires a configuration file"))?;
    let tls = web.acceptor()?;
    let assets = web.assets()?;
    let listener = TcpListener::bind((web.bind_host(), web.port)).await.context("bind client management listener")?;
    let auth = Accounts::configured(&web.user, &web.password, web.viewer.as_ref())?;
    let mut hosts = vec![authority(web.bind_host(), web.port)];
    if listener.local_addr()?.ip().is_loopback() { hosts.push(authority("localhost", web.port)); }
    if let Some(name) = web.tls.as_ref().map(|t| &t.server_name).filter(|s| !s.is_empty()) {
        hosts.push(authority(name, web.port));
    }
    let default_port = if tls.is_some() { 443 } else { 80 };
    let loopback_only = listener.local_addr()?.ip().is_loopback();
    let (drain, pending) = oneshot::channel::<DrainRequest>();
    let applied = config.status.subscribe().context("missing route status channel")?;
    let transfers = config.stream_transfers.clone().context("missing stream tracker")?;
    let shutdown = stop.clone();
    // The instance owns the deadline even if the caller disconnects.
    owner.spawn(async move {
        let request = tokio::select! {
            _ = shutdown.cancelled() => return,
            request = pending => match request { Ok(request) => request, Err(_) => return },
        };
        let outcome = tokio::select! {
            _ = shutdown.cancelled() => crate::DrainOutcome::Disconnected,
            outcome = crate::embedded::wait_for_streams(applied, request.revision, &transfers, request.grace) => outcome,
        };
        let _ = request.result.send(outcome);
        shutdown.cancel();
    });
    let endpoint = Arc::new(Endpoint {
        changes: changes::Changes::new(config, file, options, sources, updates.clone(), drain, locks),
        stop: stop.clone(), status: config.status.clone(), auth, hosts, loopback_only, default_port, assets,
    });
    owner.spawn(async move {
        let mut requests = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                accepted = listener.accept(), if requests.len() < 32 => {
                    let Ok((socket, _)) = accepted else { tokio::time::sleep(Duration::from_millis(100)).await; continue };
                    let endpoint = endpoint.clone();
                    let tls = tls.clone();
                    requests.spawn(async move {
                        let Ok(local) = socket.local_addr() else { return };
                        let _ = tokio::time::timeout(Duration::from_secs(30), async {
                            let stream: BoxedIo = match tls {
                                Some(tls) => Box::new(tls.accept(socket).await?),
                                None => Box::new(socket),
                            };
                            let service = hyper::service::service_fn(|req| endpoint.handle(req, local));
                            hyper::server::conn::http1::Builder::new().keep_alive(false).max_buf_size(16 * 1024)
                                .serve_connection(TokioIo::new(stream), service).await?;
                            Ok::<(), anyhow::Error>(())
                        }).await;
                    });
                }
                Some(_) = requests.join_next(), if !requests.is_empty() => {}
            }
        }
        drop(listener);
        // Let the stop response reach the caller, even if another accepted socket is idle.
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while requests.join_next().await.is_some() {}
        }).await;
        requests.shutdown().await;
    });
    Ok(owner)
}

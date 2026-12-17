//! Embed the same frp client engine used by the rfrpc executable.
mod embedded;
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "Only standalone configuration writes use the file publication helpers."))]
mod persistence;
pub use embedded::{Client, DrainOutcome};
pub use frp_wire::virtual_link::{self, VirtualConnector, VirtualListener};

mod config;
mod web_config;
mod dial;
mod dns;
#[cfg(feature = "standalone")]
mod direct;
#[cfg(feature = "standalone")]
mod quick;
#[cfg(feature = "standalone")]
mod directory;
#[cfg(feature = "standalone")]
mod native_admin;
mod nathole;
mod xtcp_retry;
mod health;
mod plugin;
#[cfg(feature = "standalone")]
mod reload;
mod proxy_protocol;
mod session;
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "The shared config parser validates Store records. HTTP mutations require standalone mode."))]
mod store;
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "Embedded snapshots omit the management UI and Prometheus views."))]
mod status;
mod tls;
mod udp;
#[cfg_attr(not(feature = "standalone"), expect(dead_code, reason = "Only standalone clients open and pump the host TUN device."))]
mod vnet;

#[cfg(feature = "standalone")]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
#[cfg(feature = "standalone")]
use anyhow::{bail, Context};
#[cfg(feature = "standalone")]
use rfrp_config::compat::ConfigOptions;
use tokio_util::task::TaskTracker;

#[cfg(feature = "standalone")]
const HELP: &str = "\
rfrpc — Forward local TCP services through a native or frp-compatible gateway

Usage:
  rfrpc                    Load ./rfrpc.toml, .yaml, .yml or .json
  rfrpc -s <SERVER> -m 6000:8080   Create a native TCP mapping (help map)
  rfrpc -c <launch.toml>
  rfrpc --mode frp -c <frpc.toml>
  rfrpc --mode frp --config-dir <DIR>
  rfrpc --mode frp <TYPE> [visitor] [OPTIONS]
  rfrpc help [command]

Commands:
  help [command]         Show general help or help for a command
  identity (id)          Generate or check an offline device identity and grant
  verify -c <FILE>       Check configuration and local credentials offline
  migrate (mig)          Preview legacy INI or save a new frp JSON configuration
  reload -c <FILE>       Reload native services or frp proxy and visitor definitions
  cfg -c <FILE> [-j]     Show frp configuration saves and reloads (alias: config-status)
  status (st) [NAME]     Show proxy status for -c <FILE>, filter by -t TYPE or summarize --config-dir <DIR>
  info -c <FILE> [-j]    Show native session details or frp login and reconnect state
  hb -c <FILE> [-j]      Show frp application Ping/Pong and deadlines (alias: heartbeat)
  ka -c <FILE> [-j]      Show frp yamux keepalive probes and replies (alias: keepalive)
  store ls -c <FILE>     List saved proxies and visitors without credentials
  path -c <FILE> [-j]    Show XTCP visitor paths and STCP fallback (alias: paths)
  dg [NAME] -c <FILE>    Show SUDP visitor source limits and drops (alias: datagrams)
  stop -c <FILE> [-g N]  Stop the client, optionally draining active streams for N seconds
  nat discover           Inspect UDP mappings using STUN (alias: nathole discover)
  tcp, udp, http, https, tcpmux, stcp, sudp, xtcp
                         Run one frp proxy. The private types also have a visitor subcommand

Options:
  -c, --config <FILE>    Read an rfrp launch file, or an frpc configuration with --mode frp
      --config-dir <DIR> Run one client per configuration file, recursively (alias: --config_dir)
      --mode <MODE>      Select native or frp (raw upstream configuration)
      --local            Query read-only IPC by path without parsing files (--mode frp)
      --workers <N|auto> Tokio workers for this process (1-64, default 1)
                         Place before a direct proxy or visitor command
      --api-timeout <D>  Management request timeout for status, info, cfg, hb, ka, path, reload and stop (default 30s)
      --allow-unsafe=TokenSourceExec   Allow the local frp credential helper
      --strict_config[=true|false]     Reject unknown frp config fields (default true)
  -h, --help             Show this help
  -v, -V, --version      Show the rfrpc version and the compatible frp version

Examples:
  rfrpc -c ./rfrp-client.toml
  rfrpc --mode frp -c ./frpc.toml
  rfrpc st --mode frp -c ./frpc.toml
  rfrpc info --mode frp -c ./frpc.toml
  rfrpc st --local --mode frp -c ./frpc.toml

File-based rfrpc instances without webServer.port support read-only local
status, info, hb, ka, path and dg. Use 'rfrpc help st' for access and opt-out.";

#[cfg(feature = "standalone")]
const HELP_COMMAND: &str = "\
Show general help or help for a command.

Usage:
  rfrpc help [command]

Examples:
  rfrpc help
  rfrpc help help";

#[cfg(feature = "standalone")]
#[doc(hidden)]
pub fn run_cli() -> Result<()> {
    let mut args = std::env::args().skip(1).collect();
    let runtime = rfrp_config::runtime::standalone(&mut args)?;
    let outcome = runtime.block_on(async {
        let shutdown = TaskTracker::new();
        let result = command(args, shutdown.clone()).await;
        finish_kcp(&shutdown).await;
        result
    });
    // A cancelled directory worker may still be in an OS read (e.g. a
    // named-pipe credential source). Runtime drop would wait for it forever.
    runtime.shutdown_timeout(Duration::from_secs(1));
    rfrp_config::logging::drain();
    outcome
}

// TLS alerts and the underlying KCP pumps share one deadline across all
// connections, including when several directory instances stop together.
async fn finish_kcp(tasks: &TaskTracker) {
    tasks.close();
    if tokio::time::timeout(Duration::from_secs(1), tasks.wait()).await.is_err() {
        eprintln!("KCP shutdown deadline reached with {} transport tasks pending", tasks.len());
    }
}

#[cfg(feature = "standalone")]
fn verify_frp(config: config::Config, quiet: bool) -> Result<()> {
    if let Some(sources) = &config.sources {
        sources.check_shadowed_files(None)?;
    }
    config.web_server.acceptor()?;
    config.web_server.assets()?;
    config.metrics_server.acceptor()?;
    if let Some(warning) = config.auth.token_warning() {
        eprintln!("Warning: {warning}");
    }
    for (name, proxy) in config.proxies.iter().filter(|_| !quiet) {
        if let Some(plugin::Plugin::HttpProxy(_, configured)) = &proxy.plugin {
            let ca = if *configured { "configured CA" } else { "system CAs" };
            println!("[{name:?}] http_proxy absolute HTTPS URLs use {ca} and target hostname (excludes CONNECT)");
        }
        if let Some(kind) = proxy.plugin.as_ref().and_then(plugin::Plugin::unverified_backend) {
            println!("[{name:?}] {kind} backend TLS: identity unverified (frp v0.72.0)");
        } else if proxy.plugin.as_ref().is_some_and(plugin::Plugin::backend_h2c) {
            println!("[{name:?}] backend protocol: h2c (cleartext, prior knowledge)");
        } else if proxy.plugin.as_ref().is_some_and(plugin::Plugin::backend_http2) {
            println!("[{name:?}] backend ALPN requires h2 with certificate and hostname verification");
        }
    }
    tls::for_gateway(&config).map(drop)
}

#[cfg(feature = "standalone")]
async fn command(args: Vec<String>, shutdown: TaskTracker) -> Result<()> {
    if rfrp_native::identity::handle("rfrpc", &args)? { return Ok(()); }
    if direct::selected(&args) {
        return interruptible(direct::run(args, shutdown)).await;
    }
    let (args, options) = rfrp_config::compat::ConfigOptions::from_cli(args.into_iter())?;
    if rfrp_config::compat::migrate::handle("rfrpc", rfrp_config::compat::Role::Client, &args,
        |cfg: config::Config, path| verify_frp(cfg.complete(path, options)?, true),
        rfrp_native::private_file::write_new)? {
        return Ok(());
    }
    if quick::selected(&args) {
        return interruptible(quick::run(&args)).await;
    }
    if reload::command(&args, options).await? { return Ok(()); }
    if let Some(index) = nathole::command_index(&args) {
        return nathole::command(&args, index, options.strict).await;
    }
    if args.first().is_some_and(|cmd| cmd == "help")
        && args.get(1).is_some_and(|cmd| matches!(cmd.as_str(), "nat" | "nathole")) {
        anyhow::ensure!(args.len() == 2 || (args.len() == 3 && args[2] == "discover"), "unknown nat help topic");
        println!("{}", nathole::HELP);
        return Ok(());
    }
    if rfrp_config::verify::handle_checked("rfrpc", &args, |selected, audit| match selected {
        rfrp_config::Selection::Native(path) => {
            let config = rfrp_native::config::ClientConfig::load(path)?;
            rfrp_native::session::verify_client(&config)?;
            for service in &config.services {
                if service.target_per_request() {
                    println!("[{}] target_per_request: new requests follow the current target", service.name);
                }
                if let Some(trust) = service.backend_trust() {
                    println!("[{}] HTTPS backend TLS verification: {trust}", service.name);
                    if service.backend_http2() {
                        println!("[{}] backend ALPN requires h2", service.name);
                    }
                } else if service.backend_http2() {
                    println!("[{}] backend protocol: h2c (cleartext, prior knowledge)", service.name);
                }
                if let Some(fingerprint) = service.visitor_fingerprint() {
                    println!("[{}] visitor certificate SHA-256 {fingerprint}", service.name);
                }
            }
            Ok(())
        }
        rfrp_config::Selection::Frp(path) => {
            let quiet = audit.is_some();
            let config = config::Config::load_checked(path, options, audit)?;
            verify_frp(config, quiet)
        }
    })? {
        return Ok(());
    }
    let mut args = args.into_iter().peekable();
    match args.peek().map(String::as_str) {
        None => {
            if let Some(file) = rfrp_config::discovery::find("rfrpc")? {
                return interruptible(run_client(file, None, options, None, shutdown)).await;
            }
            println!("{HELP}");
            return Ok(());
        }
        Some("help") => {
            args.next();
            let topic = args.next();
            if args.next().is_some() {
                bail!("expected at most one help topic. Run 'rfrpc help' to list commands");
            }
            match topic.as_deref() {
                None => println!("{HELP}"),
                Some("help" | "-h" | "--help") => println!("{HELP_COMMAND}"),
                Some(topic) => bail!("unknown help topic '{topic}'. Run 'rfrpc help' to list commands"),
            }
            return Ok(());
        }
        _ => {}
    }
    let mut mode = None;
    let mut path = None;
    let mut directory = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mode" if mode.is_none() => mode = Some(args.next().context("missing --mode value")?),
            "-c" | "--config" if path.is_none() => {
                path = Some(PathBuf::from(args.next().context("missing config path")?))
            }
            "--config-dir" if directory.is_none() => {
                let value = args.next().filter(|v| !v.starts_with('-')).context("missing configuration directory")?;
                directory = Some(PathBuf::from(value));
            }
            "--version" | "-v" | "-V" => {
                println!("rfrpc {} (frp v0.72.0)", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            _ => bail!("unexpected startup argument. Run 'rfrpc help' to list commands"),
        }
    }
    if let Some(dir) = directory.filter(|p| !p.as_os_str().is_empty()) {
        return directory::run(dir, mode, options, shutdown).await;
    }
    let path = path.context("missing -c <config> or --config-dir <DIR>")?;
    interruptible(run_client(path, mode, options, None, shutdown)).await
}

#[cfg(feature = "standalone")]
async fn interruptible(service: impl std::future::Future<Output = Result<()>>) -> Result<()> {
    tokio::select! {
        result = service => result,
        signal = directory::shutdown_signal() => signal.context("waiting for shutdown"),
    }
}

#[cfg(feature = "standalone")]
enum Prepared {
    Native(rfrp_native::config::ClientConfig),
    Frp(Box<config::Config>, Option<tokio_rustls::TlsConnector>, PathBuf),
}

#[cfg(feature = "standalone")]
async fn run_client(path: PathBuf, mode: Option<String>, options: ConfigOptions,
                    startup: Option<tokio::sync::OwnedSemaphorePermit>, shutdown: TaskTracker) -> Result<()> {
    let source = path.clone();
    let prepared = tokio::task::spawn_blocking(move || -> Result<Prepared> {
        match rfrp_config::select(mode.as_deref(), &source)? {
            rfrp_config::Selection::Native(path) => Ok(Prepared::Native(rfrp_native::config::ClientConfig::load(&path)?)),
            rfrp_config::Selection::Frp(path) => {
                let mut config = config::Config::load(&path, options)?;
                config.log.start()?;
                let connector = tls::for_gateway(&config)?;
                Ok(Prepared::Frp(Box::new(config), connector, path))
            }
        }
    }).await.context("client configuration loader stopped")??;
    let (config, connector, original) = match prepared {
        Prepared::Native(cfg) => {
            drop(startup);
            return native_admin::run(&path, cfg).await;
        }
        Prepared::Frp(mut config, connector, original) => {
            config.kcp_shutdown = shutdown;
            config.auth.load_startup_token().await?;
            (*config, connector, original)
        }
    };
    drop(startup);
    run_frp(config, connector, &path.display().to_string(), Some((original, options))).await
}

#[cfg(feature = "standalone")]
async fn run_frp(mut config: config::Config, connector: Option<tokio_rustls::TlsConnector>, source: &str,
                 file: Option<(PathBuf, ConfigOptions)>) -> Result<()> {
    config.log.info(format_args!("starting frp client from {source}"));
    if let Some(warning) = config.auth.token_warning() {
        config.log.warn(format_args!("{warning}"));
    }
    let mut tun = tokio::task::JoinSet::new();
    if let Some(address) = config.virtual_net.address {
        let ctl = vnet::Controller::open(address)?;
        config.controller = Some(ctl.clone());
        tun.spawn(async move { ctl.pump().await });
    }
    let (updates, desired) = tokio::sync::watch::channel(Arc::new(config.take_routes()));
    let sources = config.sources.take();
    if config.web_server.enabled() {
        config.status = status::Status::observed().0;
        config.stream_transfers = Some(tokio_util::task::TaskTracker::new());
    }
    let stop = tokio_util::sync::CancellationToken::new();
    let metrics = config.metrics_server.bind().await?;
    let sudp = config.sudp_metrics.clone();
    let locks = Arc::new(rfrp_native::metrics::LockStats::default());
    let mut admin = reload::start(&mut config, file, &updates, sources, stop.clone(), locks.clone()).await?;
    tokio::select! {
        biased;
        _ = stop.cancelled() => {}
        result = rfrp_native::metrics::serve(metrics, move || {
            let mut out = rfrp_native::metrics::process_metrics("rfrpc");
            locks.append_client(&mut out);
            sudp.metrics(&mut out);
            out
        }) => return result,
        result = reconnect(Arc::new(config), connector, desired, source) => return result,
        Some(result) = tun.join_next(), if !tun.is_empty() => return result?,
    }
    tun.shutdown().await;
    while let Some(result) = admin.join_next().await { result?; }
    Ok(())
}

async fn reconnect(config: Arc<config::Config>, connector: Option<tokio_rustls::TlsConnector>,
                   desired: tokio::sync::watch::Receiver<Arc<config::Routes>>, source: &str) -> Result<()> {
    let mut run_id = String::new();
    let mut delay = Duration::from_millis(500);
    loop {
        let before = tokio::time::Instant::now();
        config.status.connecting(&config);
        let outcome = session::run(config.clone(), &connector, &mut run_id, desired.clone()).await;
        let err = outcome
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("frps closed the connection"));
        if run_id.is_empty() && config.login_fail_exit.unwrap_or(true) {
            config.status.ended(None, session::login_failure(&err));
            config.log.error(format_args!("login failed: {err:#}"));
            return Err(err.context("login failed"));
        }
        if before.elapsed() > Duration::from_secs(30) {
            delay = Duration::from_millis(500);
        }
        config.log.warn(format_args!("session ended: {err:#}; retrying ({source})"));
        let retry = tokio::time::Instant::now() + delay + Duration::from_millis(rand::random::<u8>().into());
        config.status.ended(Some(retry), session::login_failure(&err));
        tokio::time::sleep_until(retry).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

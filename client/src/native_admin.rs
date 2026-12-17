//! Local client management. The canonical configuration path selects
//! an instance. Only its digest is used in the same-user IPC address.
use anyhow::{ensure, Context, Result};
use rfrp_native::config::ClientConfig;
use rfrp_management::Status;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(any(unix, windows))]
use rfrp_native::local;

#[cfg(any(unix, windows))]
const QUERY: &[u8] = br#"{"command":"agent_status","schema_version":1}"#;
#[cfg(any(unix, windows))]
const LIMIT: usize = 1024 * 1024;

#[cfg(any(unix, windows))]
pub(crate) fn address(file: &Path) -> Result<PathBuf> {
    instance_address(file, "rfrpc")
}

#[cfg(any(unix, windows))]
pub(crate) fn instance_address(file: &Path, prefix: &str) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let path = if file.try_exists()? { file.canonicalize()? } else {
        let parent = file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        parent.canonicalize()?.join(file.file_name().context("missing configuration filename")?)
    };
    let key = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let name = format!("{prefix}-{:x}", key);
    #[cfg(unix)]
    return Ok(local::runtime_dir().join(format!("{}.sock", &name[..prefix.len() + 33])));
    #[cfg(windows)]
    return Ok(PathBuf::from(format!(r"\\.\pipe\{name}")));
}

#[cfg(any(unix, windows))]
pub(crate) async fn serve(listener: local::Listener, request_limit: usize, response_limit: usize,
                          respond: impl Fn(&[u8]) -> Result<Vec<u8>> + Clone + Send + Sync + 'static) -> Result<()> {
    serve_async(listener, request_limit, response_limit, move |bytes| {
        std::future::ready(respond(&bytes))
    }).await
}

#[cfg(any(unix, windows))]
async fn serve_async<F>(mut listener: local::Listener, request_limit: usize, response_limit: usize,
    respond: impl Fn(Vec<u8>) -> F + Clone + Send + Sync + 'static) -> Result<()>
where F: std::future::Future<Output = Result<Vec<u8>>> + Send + 'static {
    let mut requests = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(done) = requests.join_next(), if !requests.is_empty() => {
                if let Err(error) = done { eprintln!("client status task ended: {error}"); }
            }
            result = listener.accept(), if requests.len() < 8 => {
                let mut stream = result?;
                let respond = respond.clone();
                requests.spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(3), async {
                        let request = local::receive(&mut stream, request_limit).await?;
                        let response = respond(request).await?;
                        ensure!(response.len() <= response_limit, "client status response too large");
                        local::send(&mut stream, &response).await?;
                        #[cfg(windows)]
                        {
                            use tokio::io::AsyncReadExt;
                            let _ = stream.read(&mut [0]).await;
                        }
                        Ok::<_, anyhow::Error>(())
                    }).await;
                });
            }
        }
    }
}

#[cfg(any(unix, windows))]
pub(crate) async fn run(file: &Path, config: ClientConfig) -> Result<()> {
    run_ready(file, config, None).await
}

#[cfg(any(unix, windows))]
pub(crate) async fn run_ready(file: &Path, config: ClientConfig, ready: Option<rfrp_native::session::Ready>) -> Result<()> {
    #[cfg(unix)]
    if let Some(auth) = &config.auth {
        auth.warn_if_world_readable(file);
    }
    if !config.local_status {
        if ready.is_none() { return rfrp_native::session::connect(config).await; }
        return rfrp_native::session::connect_with_ready(config, file.to_owned(), ready)?.2.await;
    }
    let path = address(file)?;
    let listener = local::Listener::bind(&path)
        .await
        .context("bind native client management")?;
    let (status, reload, connect) = rfrp_native::session::connect_with_ready(config, file.to_owned(), ready)?;
    tokio::select! {
        result = connect => result,
        result = serve_async(listener, if reload.is_some() { 256 } else { 128 }, LIMIT, move |request| {
            let status = status.clone();
            let reload = reload.clone();
            async move {
                if request == QUERY { return Ok(serde_json::to_vec(&status.snapshot())?); }
                let cmd: Action = serde_json::from_slice(&request)?;
                let (version, preview, guard) = match cmd {
                    Action::PreviewTargets { schema_version } => (schema_version, true, None),
                    Action::ReloadTargets { schema_version } => (schema_version, false, None),
                    Action::ApplyTargets { schema_version, preview_id } => (schema_version, false, Some(preview_id)),
                };
                ensure!(version == 1, "unknown agent request");
                let response = match reload {
                    None => serde_json::json!({"error":"local_reload is disabled. Enable it at startup"}),
                    Some(handler) => match handler.reload(preview, guard).await {
                        Ok(body) => body,
                        Err(err) => serde_json::json!({"error":err.to_string()}),
                    },
                };
                Ok(serde_json::to_vec(&response)?)
            }
        }) => result,
    }
}

#[cfg(any(unix, windows))]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    PreviewTargets { schema_version: u8 },
    ReloadTargets { schema_version: u8 },
    ApplyTargets { schema_version: u8, preview_id: String },
}

#[cfg(any(unix, windows))]
pub(crate) async fn reload(path: &Path, timeout: Duration, dry_run: bool,
                           expected: Option<&str>, json: bool) -> Result<()> {
    ensure!(!timeout.is_zero(), "client management request timed out before sending");
    let action = match (dry_run, expected) {
        (true, None) => Action::PreviewTargets { schema_version: 1 },
        (false, None) => Action::ReloadTargets { schema_version: 1 },
        (false, Some(value)) => {
            ensure!(value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()), "invalid preview ID");
            Action::ApplyTargets { schema_version: 1, preview_id: value.into() }
        }
        (true, Some(_)) => anyhow::bail!("--dry-run and --if-preview cannot be combined"),
    };
    let body: Value = tokio::time::timeout(timeout, async {
        let mut socket = local::connect(path).await.context("native client unavailable")?;
        local::send(&mut socket, &serde_json::to_vec(&action)?).await?;
        let bytes = local::receive(&mut socket, LIMIT).await.context("no reload reply. Check 'rfrpc info'")?;
        Ok::<_,anyhow::Error>(serde_json::from_slice(&bytes)?)
    }).await.context("reload timed out. Check 'rfrpc info' before retrying")??;
    if let Some(message) = body["error"].as_str() { anyhow::bail!("{}", message.escape_debug()); }
    ensure!(body["schema_version"] == 1 && body["mode"] == "native" && body["dry_run"] == dry_run
        && body["revision"].is_u64() && (!dry_run || body["preview_id"].is_string()),
        "invalid target reload response");
    let changes = body["changed"].as_array().context("missing target changes")?;
    if json {
        println!("{body}");
    } else {
        println!("Target revision    {}", body["revision"]);
        let count = |key: &str| body[key].as_array().map_or(0, Vec::len);
        println!("{}    {}", if dry_run { "Would change" } else { "Changed" },
            changes.len() + count("added") + count("removed"));
        for name in changes { println!("  {}", text(name)); }
        if let Some(items) = body["per_request"].as_array().filter(|items| !items.is_empty()) {
            println!("New requests on existing connections use the updated target:");
            for name in items { println!("  {}", text(name)); }
        }
        if let Some(items) = body["plugins"].as_array().filter(|rows| !rows.is_empty()) {
            println!("SERVICE\tOLD PLUGIN\tNEW PLUGIN\tCLOSE EXISTING");
            for row in items {
                println!("{}\t{}\t{}\t{}", text(&row["name"]), text(&row["from"]),
                         text(&row["to"]), text(&row["close_existing"]));
            }
        }
        if let Some(change) = body.get("default_compression_change") {
            println!("Default compression    {} -> {}", text(&change["from"]), text(&change["to"]));
            println!("Only services without an explicit compression policy inherit this default.");
        }
        if let Some(change) = body.get("pool_count_change") {
            println!("Pool requested    {} -> {}", text(&change["from"]), text(&change["to"]));
            println!("The gateway caps the target. Existing transfers stay open.");
        }
        if let Some(items) = body["compression_changes"].as_array().filter(|rows| !rows.is_empty()) {
            println!("SERVICE\tOLD COMPRESSION\tNEW COMPRESSION\tOLD COMPRESSIBLE\tNEW COMPRESSIBLE\tINHERITED");
            for row in items {
                println!("{}\t{}\t{}\t{}\t{}\t{}", text(&row["name"]), text(&row["from"]),
                         text(&row["to"]), text(&row["was_compressible"]), text(&row["compressible"]),
                         text(&row["inherited"]));
            }
            println!("Existing connections keep their codec. Check new connections with 'rfrps conn -j'.");
        }
        if let Some(ports) = body["ports"].as_array().filter(|items| !items.is_empty()) {
            println!("SERVICE\tFROM\tTO");
            for row in ports {
                println!("{}\t{}\t{}", text(&row["name"]), text(&row["from"]), text(&row["to"]));
            }
        }
        if body["gateway_update"] == true {
            if dry_run {
                println!("Gateway update required. Removing or moving a port closes its streams.");
            } else {
                println!("Gateway updated. Check 'rfrpc st' for active and suspended services.");
            }
        }
        if dry_run { println!("Preview ID         {}", text(&body["preview_id"])); }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn reload(_: &Path, _: Duration, _: bool, _: Option<&str>, _: bool) -> Result<()> {
    anyhow::bail!("local client management requires Unix or Windows")
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn run_ready(file: &Path, config: ClientConfig, ready: Option<rfrp_native::session::Ready>) -> Result<()> {
    rfrp_native::session::connect_with_ready(config, file.to_owned(), ready)?.2.await
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn run(_: &Path, config: ClientConfig) -> Result<()> {
    rfrp_native::session::connect(config).await
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn address(_: &Path) -> Result<PathBuf> {
    anyhow::bail!("local client management requires Unix or Windows")
}

#[cfg(any(unix, windows))]
pub(crate) async fn read(path: &Path, timeout: Duration) -> Result<Value> {
    ensure!(
        !timeout.is_zero(),
        "client management request timed out before sending"
    );
    tokio::time::timeout(timeout, async {
        let mut stream = local::connect(path)
            .await
            .context("native client status unavailable")?;
        local::send(&mut stream, QUERY).await?;
        let body = local::receive(&mut stream, LIMIT).await?;
        let report: Value = serde_json::from_slice(&body)?;
        ensure!(
            report["schema_version"] == 1
                && report["mode"] == "native"
                && report["phase"].is_string()
                && report["services"].is_array(),
            "invalid native client status"
        );
        Ok(report)
    })
    .await
    .context("client management request timed out")?
}

#[cfg(not(any(unix, windows)))]
pub(crate) async fn read(_: &Path, _: Duration) -> Result<Value> {
    anyhow::bail!("local client management requires Unix or Windows")
}

pub(crate) fn groups(report: &mut Value) -> Result<Status> {
    let rows = serde_json::from_value(report["services"].take())?;
    Ok(Status::from([("tcp".into(), rows)]))
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.escape_debug().to_string(),
        Value::Null => "-".to_owned(),
        other => other.to_string(),
    }
}

pub(crate) fn print(report: &mut Value, info: bool, json: bool) -> Result<()> {
    if json {
        if info {
            println!("{report}");
        } else {
            println!("{}", serde_json::to_string(&groups(report)?)?);
        }
        return Ok(());
    }
    if info {
        for (field, label) in [
            ("gateway", "Gateway"),
            ("phase", "State"),
            ("run_id", "Session"),
            ("attempts", "Attempts"),
            ("last_error", "Last error"),
            ("auth_method", "Authentication"),
            ("encryption", "Encryption"),
            ("default_compression", "Default compression"),
            ("gateway_compression", "Gateway compression"),
            ("compression_reload_ready", "Gateway reload"),
            ("uptime_seconds", "Uptime (s)"),
            ("online_seconds", "Online (s)"),
            ("active", "Active streams"),
            ("local_reload", "Local reload"),
            ("dynamic_services", "Dynamic services"),
            ("pool_requested", "Pool requested"),
            ("pool_target", "Pool target"),
            ("pool_reload_ready", "Pool reload"),
            ("pool_limit_revision", "Pool limit version"),
            ("dynamic_plugins", "Dynamic plugins"),
            ("service_reload_ready", "Service reload"),
            ("target_revision", "Target revision"),
        ] {
            println!("{label:<18} {}", text(&report[field]));
        }
        if let Some(log) = report.get("logging") {
            println!("Log instance       {}", text(&log["instance_id"]));
            println!("Log format         {} ({})", text(&log["format"]), text(&log["level"]));
            println!("Log queue          {} queued, {} dropped, {} write errors",
                     log["queued"], log["dropped"], log["write_errors"]);
        }
        if let Some(hash) = report["gateway_certificate"].get("sha256") {
            println!("Gateway SHA-256    {}", text(hash));
        }
        if let Some(hash) = report["device_certificate"].get("sha256") {
            println!("Device SHA-256     {}", text(hash));
            println!("Device valid until {} (Unix seconds)", text(&report["device_certificate"]["notAfterUnix"]));
        }
        if report["auth_method"] == "mutual_tls" && report["identity_changes"].is_u64() {
            println!("Device changes     {}", text(&report["identity_changes"]));
            println!("Key load failures  {}", text(&report["identity_load_failures"]));
            if report["device_renewals"].is_u64() {
                println!("Auto renew device  {}", text(&report["auto_renew_device"]));
                println!("Device renewals    {}", text(&report["device_renewals"]));
                println!("Renewal failures   {}", text(&report["device_renewal_failures"]));
            }
        }
        for (key, label) in [("sent", "To gateway"), ("received", "From gateway")] {
            let stats = &report["traffic"];
            let ratio = report["savings_percent"][key]
                .as_f64()
                .map_or_else(|| "-".to_owned(), |pct| format!("{pct:.2}%"));
            println!(
                "{label:<18} {} plain bytes, {} framed bytes, savings {ratio}",
                text(&stats[format!("{key}_plain")]),
                text(&stats[format!("{key}_framed")])
            );
        }
    }
    println!("NAME\tSTATUS\tLOCAL\tPLUGIN\tPORT\tZSTD\tACTIVE\tFAILED\tERROR\tPOLICY-CLOSED");
    for row in report["services"]
        .as_array()
        .context("missing native services")?
    {
        let columns = [
            &row["name"],
            &row["status"],
            &row["local_addr"],
            &row["plugin"],
            &row["port"],
            &row["compression_enabled"],
            &row["work"]["active"],
            &row["work"]["failed"],
            &row["err"],
            &row["work"]["policy_closed"],
        ];
        println!("{}", columns.map(text).join("\t"));
    }
    Ok(())
}

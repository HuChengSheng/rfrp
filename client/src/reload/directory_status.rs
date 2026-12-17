//! Read-only fan-out to the configured frpc management APIs.
use super::{local_status, management_config};
use anyhow::{ensure, Result};
use futures::{stream, StreamExt};
use rfrp_config::Selection;
use rfrp_management::{Client, Error};
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

// Each active management response is itself size limited. Drop the complete status
// after counting so the retained memory is proportional to the file count.
const CONCURRENCY: usize = 8;

#[derive(Serialize)]
struct Summary {
    file: String,
    state: &'static str,
    running: Option<usize>,
    total: Option<usize>,
    warnings: Option<usize>,
}

enum Endpoint {
    Local(PathBuf),
    Frp(PathBuf, bool),
    Web(Client),
}

fn endpoint(file: &Path, mode: Option<&str>, strict: bool, local_only: bool) -> Result<Endpoint, &'static str> {
    let selected = rfrp_config::select(mode, file).map_err(|_| "invalid_config")?;
    let path = match selected {
        Selection::Frp(path) => path,
        Selection::Native(path) => {
            if !rfrp_native::config::ClientConfig::local_status_enabled(&path)
                .map_err(|_| "invalid_config")?
            {
                return Err("disabled");
            }
            return crate::native_admin::address(&path)
                .map(Endpoint::Local)
                .map_err(|_| "invalid_config")
        }
    };
    let location = management_config(&path, strict, local_only).map_err(|_| "invalid_config")?;
    if !location.web.enabled() {
        if location.local == Some(false) { return Err("disabled"); }
        return Ok(Endpoint::Frp(path, location.local == Some(true)));
    }
    location.web.management_client()
        .map(Endpoint::Web)
        .map_err(|e| match e.downcast_ref::<Error>() {
            Some(Error::Trust) => "trust_error",
            _ => "invalid_config",
        })
}

async fn query(
    path: PathBuf,
    mode: Option<String>,
    strict: bool,
    local_only: bool,
    timeout: Duration,
) -> Result<(usize, usize, usize), &'static str> {
    let client = tokio::task::spawn_blocking(move || endpoint(&path, mode.as_deref(), strict, local_only))
        .await
        .map_err(|_| "load_failed")??;
    if timeout.is_zero() {
        return Err("timeout");
    }
    let groups = match client {
        Endpoint::Frp(file, required) => {
            local_status::read::<rfrp_management::Status>(&file, timeout, local_status::Query::Status {})
                .await.map_err(|error| {
                    if error.is::<tokio::time::error::Elapsed>() {
                        "timeout"
                    } else if !required && error.downcast_ref::<std::io::Error>().is_some_and(|e|
                        e.kind() == std::io::ErrorKind::NotFound) {
                        // A stock frpc with its web listener off also has no local endpoint.
                        "disabled"
                    } else {
                        "unavailable"
                    }
                })?
        }
        Endpoint::Local(address) => {
            let mut report =
                crate::native_admin::read(&address, timeout)
                    .await
                    .map_err(|error| {
                        if error.is::<tokio::time::error::Elapsed>() {
                            "timeout"
                        } else {
                            "unavailable"
                        }
                    })?;
            crate::native_admin::groups(&mut report).map_err(|_| "invalid_response")?
        }
        Endpoint::Web(client) => client
            .with_timeout(timeout)
            .get_all_proxy_status()
            .await
            .map_err(|e| match e {
                Error::Unavailable => "unavailable",
                Error::Timeout => "timeout",
                Error::Unauthorized(_) => "unauthorized",
                Error::Tls => "tls_error",
                Error::TooLarge => "too_large",
                Error::InvalidResponse => "invalid_response",
                _ => "rejected",
            })?,
    };
    let (mut running, mut total, mut warnings) = (0, 0, 0);
    for proxy in groups.values().flatten() {
        total += 1;
        running += usize::from(proxy.status == "running");
        warnings += usize::from(
            !proxy.err.is_empty()
                || matches!(proxy.status.as_str(), "start error" | "check failed"),
        );
    }
    Ok((running, total, warnings))
}

pub(super) async fn show(
    dir: &Path,
    mode: Option<&str>,
    strict: bool,
    local_only: bool,
    timeout: Duration,
    json: bool,
) -> Result<()> {
    ensure!(
        matches!(mode, None | Some("frp" | "native")),
        "unknown --mode; expected native or frp"
    );
    let scan = rfrp_config::directory::scan(dir)?;
    let mut rows: Vec<_> = stream::iter(scan.files.into_iter().enumerate())
        .map(|(index, path)| async move {
            let file = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let mut item = Summary {
                file,
                state: "ok",
                running: None,
                total: None,
                warnings: None,
            };
            match query(path, mode.map(str::to_owned), strict, local_only, timeout).await {
                Ok((running, total, warnings)) => {
                    item.running = Some(running);
                    item.total = Some(total);
                    item.warnings = Some(warnings);
                }
                Err(state) => item.state = state,
            }
            (index, item)
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    rows.sort_unstable_by_key(|(index, _)| *index);
    let items: Vec<_> = rows.into_iter().map(|(_, item)| item).collect();
    let failed = items.iter().filter(|row| row.state != "ok").count() + scan.errors;
    if json {
        #[derive(Serialize)]
        struct Report {
            items: Vec<Summary>,
            scan_errors: usize,
            failed: usize,
        }
        println!(
            "{}",
            serde_json::to_string(&Report {
                items,
                scan_errors: scan.errors,
                failed
            })?
        );
    } else {
        println!("FILE\tAPI\tRUNNING\tTOTAL\tWARNINGS");
        let cell = |n: Option<usize>| n.map_or_else(|| "-".to_owned(), |n| n.to_string());
        for row in items {
            println!(
                "{}\t{}\t{}\t{}\t{}",
                row.file.escape_debug(),
                row.state,
                cell(row.running),
                cell(row.total),
                cell(row.warnings)
            );
        }
    }
    ensure!(
        failed == 0,
        "could not query {failed} client configurations"
    );
    Ok(())
}

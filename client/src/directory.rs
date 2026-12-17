use anyhow::{ensure, Context, Result};
use rfrp_config::compat::ConfigOptions;
use std::{path::PathBuf, sync::Arc};
use tokio::{sync::Semaphore, task::JoinSet};

pub(super) async fn run(dir: PathBuf, mode: Option<String>, options: ConfigOptions,
                        shutdown: tokio_util::task::TaskTracker) -> Result<()> {
    let scan = rfrp_config::directory::scan(&dir)?;
    let mut errors = scan.errors;
    let count = scan.files.len();
    let mut clients = JoinSet::new();
    // Limit concurrent decoding, certificate loading and credential acquisition.
    // The permit is released before the first dial or reconnect delay.
    let parallel = std::thread::available_parallelism().map_or(1, |n| n.get());
    // A single stalled read must leave a slot for a sibling on a one-CPU host.
    let slots = Arc::new(Semaphore::new(parallel.max(2)));
    for path in scan.files {
        let mode = mode.clone();
        let slots = slots.clone();
        let shutdown = shutdown.clone();
        clients.spawn(async move {
            let slot = slots.acquire_owned().await?;
            super::run_client(path.clone(), mode, options, Some(slot), shutdown).await
                .with_context(|| format!("client service for {}", path.display()))
        });
    }
    let stop = shutdown_signal();
    tokio::pin!(stop);
    while !clients.is_empty() {
        tokio::select! {
            signal = &mut stop => {
                signal.context("listening for shutdown")?;
                clients.shutdown().await;
                return Ok(());
            }
            Some(result) = clients.join_next() => {
                if let Err(err) = result.context("directory client task stopped").and_then(|r| r) {
                    eprintln!("{err:#}");
                    errors += 1;
                }
            }
        }
    }
    ensure!(errors == 0, "{errors} errors running client directory {}", dir.display());
    if count == 0 { println!("no configuration files in {}", dir.display()); }
    Ok(())
}

#[cfg(unix)]
pub(super) async fn shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal,
        _ = term.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
pub(super) async fn shutdown_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

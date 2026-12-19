use super::trim_file_token;
use anyhow::{anyhow, ensure, Context, Result};
use serde::Deserialize;
use std::{path::{Path, PathBuf}, time::Duration};
#[cfg(not(windows))]
use std::process::Stdio;
#[cfg(not(windows))]
use tokio::{io::AsyncReadExt, process::Command};
#[cfg(not(windows))]
use tokio::time::timeout;

#[cfg(windows)]
mod windows;

const LIMIT: usize = 64 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(8);

/// Shared and OIDC credentials have different lifetimes, but the same
/// bounded file format. Follow rotated secret symlinks and inspect the
/// opened handle, so a pathname replacement cannot change this read.
pub fn read_token_file(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NONBLOCK | OFlags::NOCTTY).bits() as i32);
    }
    let file = options.open(path).context("opening token file")?;
    let metadata = file.metadata().context("checking token file")?;
    ensure!(metadata.is_file(), "token source must be a regular file");
    ensure!(metadata.len() <= LIMIT as u64, "token file exceeds 64 KiB");
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    // Metadata can be stale or zero for virtual files. Cap the actual
    // read independently and never silently accept a truncated secret.
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).context("reading token file")?;
    ensure!(bytes.len() <= LIMIT, "token file exceeds 64 KiB");
    Ok(trim_file_token(&bytes).to_vec())
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecPolicy {
    allow_token_source: bool,
}

#[derive(Clone, Copy)]
pub struct ConfigOptions {
    pub strict: bool,
    pub exec: ExecPolicy,
}

impl ConfigOptions {
    /// Global frp options are shared by startup and offline verify.
    pub fn from_cli(args: impl Iterator<Item = String>) -> Result<(Vec<String>, Self)> {
        let mut remaining = Vec::new();
        let mut options = Self { strict: true, exec: ExecPolicy::default() };
        let mut args = args;
        while let Some(arg) = args.next() {
            if let Some(dir) = arg.strip_prefix("--config_dir=").or_else(|| arg.strip_prefix("--config-dir=")) {
                remaining.extend(["--config-dir".to_owned(), dir.to_owned()]);
                continue;
            }
            let arg = if arg == "--config_dir" { "--config-dir".to_owned() } else { arg };
            if arg == "--strict_config" {
                options.strict = true;
                continue;
            }
            if let Some(value) = arg.strip_prefix("--strict_config=") {
                options.strict = match value {
                    "1" | "t" | "T" | "true" | "True" | "TRUE" => true,
                    "0" | "f" | "F" | "false" | "False" | "FALSE" => false,
                    _ => anyhow::bail!("--strict_config requires a boolean"),
                };
                continue;
            }
            let value = if arg == "--allow-unsafe" {
                args.next().context("missing value for --allow-unsafe")?
            } else if let Some(value) = arg.strip_prefix("--allow-unsafe=") {
                value.to_owned()
            } else {
                let takes_value = matches!(arg.as_str(), "-c" | "--config" | "--config-dir" | "--mode" | "--admin-socket");
                remaining.push(arg);
                if takes_value {
                    remaining.extend(args.next());
                }
                continue;
            };
            for feature in value.split(',') {
                ensure!(feature == "TokenSourceExec", "unsupported --allow-unsafe feature");
                options.exec.allow_token_source = true;
            }
        }
        Ok((remaining, options))
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecSource {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<Environment>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Environment {
    name: String,
    #[serde(default)]
    value: String,
}

impl ExecSource {
    pub fn from_argv(argv: &[String]) -> Result<Self> {
        let (command, args) = argv.split_first().context("expected an absolute helper path followed by optional arguments")?;
        ensure!(Path::new(command).is_absolute(), "use an absolute credential helper path");
        Ok(Self { command: command.clone(), args: args.to_vec(), env: Vec::new() })
    }

    pub fn authorize(&self, policy: ExecPolicy) -> Result<AuthorizedExec> {
        ensure!(policy.allow_token_source, "exec token source requires --allow-unsafe=TokenSourceExec");
        ensure!(!self.command.is_empty() && !self.command.contains('\0'), "invalid credential helper command");
        ensure!(self.args.iter().all(|s| !s.contains('\0')), "invalid credential helper argument");
        for entry in &self.env {
            ensure!(!entry.name.is_empty() && !entry.name.contains(['=', '\0']) && !entry.value.contains('\0'),
                "invalid credential helper environment");
        }
        #[cfg(windows)]
        windows::validate(&self.command)?;
        Ok(AuthorizedExec(self.clone()))
    }
}

pub struct AuthorizedExec(ExecSource);

// Resolve bare names using the parent's PATH before applying child environment
// overrides, as Go's exec.Command does. Relative PATH entries need an explicit ./.
fn executable(name: &str) -> Result<PathBuf> {
    let path = Path::new(name);
    #[cfg(windows)]
    let path = &path.with_extension("exe");
    if path.components().count() > 1 || path.is_absolute() {
        return Ok(path.to_owned());
    }
    let search = std::env::var_os("PATH").context("missing PATH for credential helper")?;
    for dir in std::env::split_paths(&search) {
        let candidate = dir.join(path);
        if !candidate.is_file() {
            continue;
        }
        #[cfg(unix)]
        if rustix::fs::access(&candidate, rustix::fs::Access::EXEC_OK).is_err() {
            continue;
        }
        ensure!(candidate.is_absolute(), "relative PATH match for credential helper; specify an explicit path");
        return Ok(candidate);
    }
    Err(anyhow!("credential helper executable not found"))
}

#[cfg(unix)]
struct ProcessGroup(Option<rustix::process::Pid>);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

impl AuthorizedExec {
    pub async fn read(&self) -> Result<Vec<u8>> {
        self.read_until(std::future::pending()).await
    }

    /// The Windows owner closes its kill-on-close job even if cancellation
    /// races a suspended process being returned by the startup task.
    #[cfg(windows)]
    pub async fn read_until(&self, stop: impl std::future::Future<Output = ()>) -> Result<Vec<u8>> {
        tokio::select! {
            biased;
            _ = stop => Err(anyhow!("credential helper cancelled")),
            result = windows::read(self.0.clone()) => result,
        }
    }

    /// Observe shutdown inside the child owner. Dropping the read future
    /// from outside would kill the process without waiting for it to exit.
    #[cfg(not(windows))]
    pub async fn read_until(&self, stop: impl std::future::Future<Output = ()>) -> Result<Vec<u8>> {
        let mut command = Command::new(executable(&self.0.command)?);
        command.args(&self.0.args)
            .envs(self.0.env.iter().map(|e| (&e.name, &e.value)))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().context("starting credential helper")?;
        #[cfg(unix)]
        let mut group = ProcessGroup(child.id().and_then(|id| rustix::process::Pid::from_raw(id as i32)));
        let stdout = child.stdout.take().context("missing credential helper stdout")?;
        let read = timeout(TIME_LIMIT, async {
            let mut data = Vec::new();
            stdout.take(LIMIT as u64 + 1).read_to_end(&mut data).await?;
            ensure!(data.len() <= LIMIT, "credential helper output exceeds 64 KiB");
            let status = child.wait().await?;
            #[cfg(unix)]
            { group.0 = None; } // The leader was reaped. Its PID can be reused.
            ensure!(status.success(), "credential helper exited unsuccessfully ({status})");
            Ok(trim_file_token(&data).to_vec())
        });
        let result = tokio::select! {
            biased;
            _ = stop => Err(anyhow!("credential helper cancelled")),
            result = read => result.context("credential helper timed out").and_then(|inner| inner),
        };
        if result.is_err() {
            #[cfg(unix)]
            drop(group);
            if child.id().is_some() {
                child.kill().await.context("stopping credential helper")?;
            }
        }
        result
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_startup_can_retry_the_same_source() -> Result<()> {
        let mut config: crate::compat::AuthConfig<()> = serde_json::from_value(serde_json::json!({
            "tokenSource": {"type":"exec", "exec":{"command":"/bin/echo","args":["test-value"]}}
        }))?;
        config.resolve(ExecPolicy { allow_token_source: true })?;
        let error = config.load_startup_token_until(std::future::ready(())).await.unwrap_err();
        assert_eq!(error.to_string(), "credential helper cancelled");
        assert!(config.has_startup_token());
        assert!(config.token.is_empty());
        config.load_startup_token().await?;
        assert_eq!(config.token, b"test-value");
        Ok(())
    }
}

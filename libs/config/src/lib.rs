//! Select the frp configuration before invoking either role's upstream parser.
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

pub mod verify;
pub mod logging;
pub mod compat;
pub mod directory;
pub mod runtime;
pub mod discovery;

pub const FRP_TARGET: &str = "0.72.0";

pub enum Selection {
    Native(PathBuf),
    Frp(PathBuf),
}

/// Select a protocol before applying that protocol's defaults.
pub fn select(mode: Option<&str>, path: &Path) -> Result<Selection> {
    match mode {
        Some("native") => Ok(Selection::Native(path.to_owned())),
        Some(_) => resolve(mode, path).map(Selection::Frp),
        None => {
            let input = fs::read_to_string(path).context("read rfrp configuration")?;
            match discovery::mode(path, &input)?.as_deref() {
                None | Some("native") => Ok(Selection::Native(path.to_owned())),
                Some("frp") => resolve_launch(&input, path).map(Selection::Frp),
                Some(_) => bail!("unknown mode; expected native or frp"),
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    schema_version: u32,
    mode: String,
    compat: Compat,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Compat {
    target: String,
    config_file: PathBuf,
}

/// The command-line mode selects a raw frp file. Omitting it selects an rfrp
/// launch file. Relative references start at the launch file's directory.
pub fn resolve(mode: Option<&str>, path: &Path) -> Result<PathBuf> {
    match mode {
        Some("frp") => Ok(path.to_owned()),
        Some(_) => bail!("unknown --mode; expected native or frp"),
        None => resolve_launch(&fs::read_to_string(path).context("read rfrp launch file")?, path),
    }
}

fn resolve_launch(input: &str, path: &Path) -> Result<PathBuf> {
    // TOML errors may quote the input, including credentials in an accidental raw config.
    let launch: Launch = toml::from_str(input).map_err(|e| {
        let line = e.span().map(|span| input.bytes().take(span.start).filter(|b| *b == b'\n').count() + 1);
        anyhow::anyhow!("invalid rfrp launch file at line {}; use --mode frp for upstream configuration", line.unwrap_or(1))
    })?;
    ensure!(launch.schema_version == 1, "unsupported rfrp schema_version; expected 1");
    ensure!(launch.mode == "frp", "unsupported launch mode; this release supports frp");
    ensure!(launch.compat.target == FRP_TARGET, "unsupported frp compatibility target; expected {FRP_TARGET}");
    ensure!(!launch.compat.config_file.as_os_str().is_empty(), "compat.config_file is empty");
    Ok(path.parent().unwrap_or(Path::new(".")).join(launch.compat.config_file))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "schema_version=1\nmode='frp'\n[compat]\ntarget='0.72.0'\nconfig_file='sub/frp.toml'";


    #[test]
    fn wrapper_paths_follow_wrapper_location() {
        assert_eq!(resolve_launch(VALID, Path::new("conf/rfrp.toml")).unwrap(), Path::new("conf/sub/frp.toml"));
    }

    #[test]
    fn explicit_mode_uses_original_file() {
        let path = Path::new("etc/original.toml");
        assert_eq!(resolve(Some("frp"), path).unwrap(), path);
        assert!(resolve(Some("other"), path).is_err());
    }

    #[test]
    fn invalid_schema_mode_target_and_fields_fail_without_echoing_secrets() {
        for invalid in [
            VALID.replace("version=1", "version=9"),
            VALID.replace("'frp'", "'native'"),
            VALID.replace("0.72.0", "other"),
            format!("auth_token='secret-in-file'\n{VALID}"),
            format!("{VALID}\nunknown='secret-in-file'"),
            "auth.token='secret-in-file'".into(),
        ] {
            let err = resolve_launch(&invalid, Path::new("rfrp.toml")).unwrap_err();
            assert!(!format!("{err:#}").contains("secret-in-file"));
        }
    }
}

//! Role-specific configuration discovery. Never treat an unreadable file as absent.
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    fs,
    io,
    path::{Path, PathBuf},
};

/// Include the identity inside the container, which can differ from the host user.
pub fn read_error(path: &Path, error: io::Error) -> anyhow::Error {
    #[cfg(unix)]
    if error.kind() == io::ErrorKind::PermissionDenied {
        return anyhow::Error::new(error).context(format!(
            "cannot read {} as uid={} gid={}. Check file read access and directory traversal permissions",
            path.display(),
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw()
        ));
    }
    anyhow::Error::new(error).context(format!("cannot read {}", path.display()))
}

pub fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|err| read_error(path, err))
}

pub fn check_directory(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(dir)?;
        ensure!(
            meta.mode() & 0o022 == 0
                && (meta.uid() == rustix::process::geteuid().as_raw() || meta.uid() == 0),
            "unsafe working directory, use a private directory or an explicit -c path"
        );
    }
    #[cfg(not(unix))]
    ensure!(dir.is_dir(), "expected a configuration directory");
    Ok(())
}

pub fn find(role: &str) -> Result<Option<PathBuf>> {
    let mut found = None;
    for ext in ["toml", "yaml", "yml", "json"] {
        let path = PathBuf::from(format!("{role}.{ext}"));
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(read_error(&path, e)),
        };
        check_directory(Path::new("."))?;
        ensure!(
            meta.is_file() && !meta.is_symlink(),
            "expected a regular configuration file: {}",
            path.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                (meta.uid() == rustix::process::geteuid().as_raw() || meta.uid() == 0)
                    && meta.mode() & 0o022 == 0,
                "automatic discovery requires {} to be owned by the service user or root and not writable by group or others. Use -c for a trusted host-managed file",
                path.display()
            );
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(
                meta.file_attributes() & 0x400 == 0,
                "configuration reparse point rejected"
            );
        }
        if let Some(ref previous) = found {
            anyhow::bail!(
                "multiple configurations ({previous:?}, {}), choose one with -c",
                path.display()
            );
        }
        found = Some(path);
    }
    Ok(found)
}

pub fn decode<T: DeserializeOwned>(path: &Path, text: &str) -> Result<T> {
    ensure!(
        text.len() <= 4 * 1024 * 1024 && !text.trim().is_empty(),
        "expected a nonempty configuration up to 4 MiB"
    );
    match path.extension().and_then(|s| s.to_str()) {
        Some("json") => {
            let value = rfrp_json::parse(text.as_bytes()).context("invalid native JSON")?;
            serde_json::from_value(value).map_err(|_| anyhow::anyhow!("invalid native JSON fields"))
        }
        Some("yaml" | "yml") => {
            let mut opt = serde_saphyr::Options::default();
            opt.with_snippet = false;
            let value: serde_json::Value = serde_saphyr::from_str_with_options(text, opt)
                .map_err(|_| anyhow::anyhow!("invalid native YAML"))?;
            serde_json::from_value(value).map_err(|_| anyhow::anyhow!("invalid native YAML fields"))
        }
        _ => toml::from_str(text).map_err(|err| {
            let line = err.span().map(|s| {
                text.as_bytes()[..s.start]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count()
                    + 1
            });
            anyhow::anyhow!(
                "invalid native configuration in {} at line {}",
                path.display(),
                line.unwrap_or(1)
            )
        }),
    }
}

pub fn mode(path: &Path, text: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Header {
        mode: Option<String>,
    }
    Ok(decode::<Header>(path, text)?.mode)
}

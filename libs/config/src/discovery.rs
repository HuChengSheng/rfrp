//! Role-specific configuration discovery. Never treat an unreadable file as absent.
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    fs,
    io,
    path::{Path, PathBuf},
};

/// Include the identity inside the container, which can differ from the host user.
pub fn read_error(path: &Path, error: io::Error) -> anyhow::Error {
    if error.kind() == io::ErrorKind::NotFound {
        return anyhow::Error::new(error).context(format!(
            "file {path:?} not found. Check the path and container mount. Relative credential paths start at the configuration directory"
        ));
    }
    if error.kind() == io::ErrorKind::IsADirectory {
        return anyhow::Error::new(error).context(format!(
            "{path:?} is a directory. Mount an existing file or pass its full filename with -c"
        ));
    }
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

pub const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;

pub fn read(path: &Path) -> Result<String> {
    let mut text = String::new();
    read_into(path, MAX_CONFIG_BYTES, &mut text)?;
    Ok(text)
}

/// Apply the same size and file type checks before mode selection and during reload.
pub fn read_into(path: &Path, remaining: usize, text: &mut String) -> Result<()> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options
        .open(path)
        .map_err(|e| read_error(path, e))?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(read_error(path, io::ErrorKind::IsADirectory.into()));
    }
    ensure!(meta.is_file(), "expected a regular configuration file at {}", path.display());
    text.clear();
    let limit = remaining.min(MAX_CONFIG_BYTES);
    file.take(limit as u64 + 1).read_to_string(text).map_err(|e| read_error(path, e))?;
    ensure!(text.len() <= limit, "main configuration and fragments exceed 4 MiB while reading {}", path.display());
    Ok(())
}

pub fn check_directory(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(dir)?;
        ensure!(meta.is_dir(), "expected a configuration directory");
        if meta.mode() & 0o022 != 0 || (meta.uid() != rustix::process::geteuid().as_raw() && meta.uid() != 0) {
            eprintln!("Warning: verify that the owner and writers of {dir:?} are trusted before using automatic configuration discovery.");
        }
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
            if (meta.uid() != rustix::process::geteuid().as_raw() && meta.uid() != 0) || meta.mode() & 0o022 != 0 {
                eprintln!("Warning: automatically discovered {path:?} can be changed by another user. Check the mount owner and permissions.");
            }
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
    use crate::diagnostic::{json_position, parse_error, reason, yaml_position};
    ensure!(
        text.len() <= MAX_CONFIG_BYTES && !text.trim().is_empty(),
        "{} must contain a nonempty configuration up to 4 MiB", path.display()
    );
    match path.extension().and_then(|s| s.to_str()) {
        Some("json") => {
            rfrp_json::parse(text.as_bytes()).map_err(|e| parse_error(
                path, if e.duplicate { "duplicate JSON member" } else { "invalid JSON" },
                json_position(text, e.line, e.column), ". Check JSON syntax and duplicate keys",
            ))?;
            serde_json::from_str(text).map_err(|e| parse_error(
                path, "invalid JSON configuration", json_position(text, e.line(), e.column()),
                format_args!(": {}", reason(&e.to_string())),
            ))
        }
        Some("yaml" | "yml") => {
            let mut opt = serde_saphyr::Options::default();
            opt.with_snippet = false;
            let value: serde_json::Value = serde_saphyr::from_str_with_options(text, opt.clone())
                .map_err(|e| parse_error(path, "invalid YAML", yaml_position(&e),
                    ". Check indentation, mapping keys and quotes"))?;
            serde_json::from_value(value).map_err(|err| {
                // Keep Value normalization authoritative. Recover coordinates
                // from the typed decoder only when normalization lost them.
                let at = serde_saphyr::from_str_with_options::<T>(text, opt)
                    .err().as_ref().and_then(yaml_position);
                parse_error(path, "invalid YAML fields", at, format_args!(": {}", reason(&err.to_string())))
            })
        }
        _ => toml::from_str(text).map_err(|err| crate::diagnostic::toml_error(path, text, err, false)),
    }
}

pub fn mode(path: &Path, text: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Header {
        mode: Option<String>,
    }
    Ok(decode::<Header>(path, text)?.mode)
}

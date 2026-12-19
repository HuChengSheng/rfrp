//! Private configuration snapshots and shared publication helpers.
#[doc(hidden)]
pub mod persistence;
use anyhow::{Context, Result};
use std::{io::{self, Write}, path::Path};
use tempfile::NamedTempFile;

pub fn stage(parent: &Path) -> io::Result<NamedTempFile> {
    #[cfg(windows)]
    return tempfile::Builder::new().make_in(parent, |path| crate::windows::private_file(path));
    #[cfg(not(windows))]
    NamedTempFile::new_in(parent)
}

pub fn replace_checked(path: &Path, previous: &str, data: &str) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut staged = stage(parent)?;
    staged.write_all(data.as_bytes())?;
    staged.as_file().sync_all()?;
    anyhow::ensure!(std::fs::symlink_metadata(path)?.is_file(), "not a regular configuration file");
    let mut current = std::fs::File::open(path)?;
    current.try_lock().context("configuration busy")?;
    use std::io::Read;
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    (&mut current).take(previous.len() as u64 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.as_slice() == previous.as_bytes(), "configuration changed on disk");
    staged.persist(path).map_err(|e| e.error).context("replace configuration")?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut file = stage(parent).context("creating a private configuration file")?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.into_temp_path().persist_noclobber(path)
        .map_err(|e| e.error).context("publishing configuration (destination must be new)")?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all().context("configuration created but directory sync failed")?;
    Ok(())
}

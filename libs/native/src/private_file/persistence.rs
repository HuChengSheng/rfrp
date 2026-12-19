//! Same-directory publication shared by native and frp stores and config saves.
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};
use tempfile::NamedTempFile;

pub use super::stage;

#[derive(Clone, Copy)]
pub enum StoreMode {
    Native,
    Frp,
}

/// A best-effort startup check. Never create the Store or its lock here.
pub fn probe_store(path: &Path, mode: StoreMode) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut dir = std::path::absolute(parent)?;
    if matches!(mode, StoreMode::Frp) {
        // The frp writer creates missing subdirectories on its first write.
        while !dir.try_exists()? {
            if !dir.pop() {
                return Err(io::ErrorKind::NotFound.into());
            }
        }
    }
    let mut temp = stage(&dir)?;
    std::io::Write::write_all(&mut temp, b"rfrpc")?;
    temp.close()?;
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    // Native replaces the snapshot by rename. The frp writer additionally
    // checks write access to an existing file for compatibility.
    let existing = matches!(mode, StoreMode::Frp).then_some(path);
    for target in std::iter::once(Path::new(&lock)).chain(existing) {
        let mut options = OpenOptions::new();
        options.write(true).read(true);
        no_follow(&mut options);
        match options.open(target) {
            Ok(file) => regular(&file.metadata()?)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

// Keep the lock on a stable sibling across replacement. Never follow a
// symlink or block opening a special file at the lock path.
pub fn lock_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    no_follow(&mut opts);
    let file = opts.open(path)?;
    regular(&file.metadata()?)?;
    Ok(file)
}

pub fn no_follow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

pub fn regular(meta: &std::fs::Metadata) -> io::Result<()> {
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    Ok(())
}

pub fn publish(stage: NamedTempFile, path: &Path, existing: bool) -> io::Result<()> {
    stage.as_file().sync_all()?;
    publish_synced(stage, path, existing)
}

pub(crate) fn publish_synced(stage: NamedTempFile, path: &Path, existing: bool) -> io::Result<()> {
    if existing {
        #[cfg(windows)]
        replace(stage, path)?;
        #[cfg(not(windows))]
        stage.persist(path)?;
    } else {
        #[cfg(windows)]
        let stage = stage.into_temp_path();
        stage.persist_noclobber(path)?;
    }
    Ok(())
}

#[cfg(windows)]
fn replace(stage: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let stage = stage.into_temp_path();
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    // Resolve directories only. In particular, a relative frpc Store path
    // can contain forward slashes, which verbatim Win32 paths do not accept.
    let absolute = |file: &Path| -> io::Result<_> {
        let parent = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Ok(wide(&parent.canonicalize()?.join(
            file.file_name().ok_or(io::ErrorKind::InvalidInput)?,
        )))
    };
    let (target, source) = (absolute(path)?, absolute(&stage)?);
    // ReplaceFileW carries the destination's discretionary ACL onto the new file.
    // The two terminated buffers remain valid for this synchronous call.
    let ok = unsafe {
        ReplaceFileW(
            target.as_ptr(),
            source.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

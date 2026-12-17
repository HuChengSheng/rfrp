//! Same-directory, synchronized publication of sensitive CLI-managed files.
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};
use tempfile::NamedTempFile;

pub(crate) use rfrp_native::private_file::stage;

// Keep the lock on a stable sibling across replacement. Never follow a
// symlink or block opening a special file at the lock path.
pub(crate) fn lock_file(path: &Path) -> io::Result<File> {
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

pub(crate) fn no_follow(options: &mut OpenOptions) {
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

pub(crate) fn regular(meta: &std::fs::Metadata) -> io::Result<()> {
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

pub(crate) fn publish(stage: NamedTempFile, path: &Path, existing: bool) -> io::Result<()> {
    stage.as_file().sync_all()?;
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
        let parent = file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        Ok(wide(&parent.canonicalize()?.join(file.file_name().ok_or(io::ErrorKind::InvalidInput)?)))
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

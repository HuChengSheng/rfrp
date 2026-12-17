//! Process-local management transport shared by rfrpc and rfrps.
use anyhow::{ensure, Result};
#[cfg(unix)]
use anyhow::Context;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// Callers can distinguish a duplicate owner from an unavailable runtime
// directory without parsing platform-specific error messages.
#[derive(Debug)]
pub struct InstanceInUse;

impl std::fmt::Display for InstanceInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("admin instance is already running")
    }
}

impl std::error::Error for InstanceInUse {}

/// A missing/refused IPC endpoint. Invalid paths, permissions, timeouts,
/// configuration reads and bad protocol replies must remain separate.
#[derive(Debug)]
pub struct EndpointUnavailable;

impl std::fmt::Display for EndpointUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("local management endpoint unavailable")
    }
}

impl std::error::Error for EndpointUnavailable {}

fn classify_connect(error: anyhow::Error) -> anyhow::Error {
    if error.downcast_ref::<std::io::Error>().is_some_and(|e| matches!(e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)) {
        error.context(EndpointUnavailable)
    } else {
        error
    }
}

#[cfg(windows)]
mod pipe;
#[cfg(unix)]
use std::{
    fs::{self, File},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

#[cfg(unix)]
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("rfrp-{}", rustix::process::geteuid().as_raw()))
}

#[cfg(unix)]
fn check_dir(path: &Path, create: bool) -> Result<()> {
    let dir = path
        .parent()
        .context("admin socket needs a parent directory")?;
    // A bare filename has an empty parent. Check the current directory
    // with the same ownership and permission requirements as an absolute path.
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    if create {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o077 == 0,
        "admin socket directory must be owned by the current user with mode 0700: {}",
        dir.display()
    );
    Ok(())
}

pub async fn receive(stream: &mut (impl AsyncRead + Unpin), limit: usize) -> Result<Vec<u8>> {
    let len = stream.read_u32().await? as usize;
    ensure!(len <= limit, "admin message exceeds size limit");
    let mut data = vec![0; len];
    stream.read_exact(&mut data).await?;
    Ok(data)
}
pub async fn send(stream: &mut (impl AsyncWrite + Unpin), value: &[u8]) -> Result<()> {
    stream.write_u32(value.len().try_into()?).await?;
    stream.write_all(value).await?;
    Ok(())
}

#[cfg(unix)]
pub struct Listener {
    socket: UnixListener,
    path: PathBuf,
    id: (u64, u64),
    _lock: File,
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        // A replacement file must survive shutdown of the old process.
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && (m.dev(), m.ino()) == self.id)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
impl Listener {
    pub async fn bind(path: &Path) -> Result<Self> {
        check_dir(path, true)?;
        let mut lock_name = path.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_name)?;
        lock.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => anyhow::Error::new(InstanceInUse),
            std::fs::TryLockError::Error(e) => anyhow::Error::new(e).context("locking admin instance"),
        })?;
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                ensure!(
                    meta.file_type().is_socket(),
                    "admin path already exists and is not a socket"
                );
                match UnixStream::connect(path).await {
                    Ok(_) => return Err(InstanceInUse.into()),
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(path)?
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let listener = UnixListener::bind(path)?;
        let meta = fs::symlink_metadata(path)?;
        Ok(Self {
            socket: listener,
            path: path.to_owned(),
            id: (meta.dev(), meta.ino()),
            _lock: lock,
        })
    }

    pub async fn accept(&mut self) -> Result<UnixStream> {
        loop {
            let (stream, _) = self.socket.accept().await?;
            if stream
                .peer_cred()
                .is_ok_and(|peer| peer.uid() == rustix::process::geteuid().as_raw())
            {
                return Ok(stream);
            }
        }
    }
}

#[cfg(unix)]
pub async fn connect(path: &Path) -> Result<UnixStream> {
    check_dir(path, false).map_err(classify_connect).with_context(|| format!("opening {}", path.display()))?;
    let stream = UnixStream::connect(path).await.map_err(|e| classify_connect(e.into()))?;
    ensure!(
        stream.peer_cred()?.uid() == rustix::process::geteuid().as_raw(),
        "unexpected server identity"
    );
    Ok(stream)
}

#[cfg(windows)]
pub struct Listener {
    socket: tokio::net::windows::named_pipe::NamedPipeServer,
    path: PathBuf,
    _lock: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl Listener {
    pub async fn bind(path: &Path) -> Result<Self> {
        let lock = pipe::claim(path)?;
        Ok(Self {
            socket: pipe::create(path, true)?,
            path: path.to_owned(),
            _lock: lock,
        })
    }

    pub async fn accept(&mut self) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_NO_DATA};
        loop {
            let connected = self.socket.connect().await;
            let current = std::mem::replace(&mut self.socket, pipe::create(&self.path, false)?);
            match connected {
                Ok(()) => return Ok(current),
                Err(e)
                    if matches!(
                        e.raw_os_error().map(|code| code as u32),
                        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA)
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(windows)]
pub async fn connect(path: &Path) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    pipe::connect(path).await.map_err(classify_connect)
}

//! Resolve each Unix endpoint once. Abstract addresses have no filesystem base.
use anyhow::{ensure, Context, Result};
use std::{
    os::unix::{ffi::OsStrExt, net::SocketAddr},
    path::Path,
};
use tokio::net::{unix, UnixStream};

#[derive(Clone)]
pub struct Endpoint(unix::SocketAddr);

impl Endpoint {
    pub fn new(base: &Path, path: &Path) -> Result<Self> {
        let raw = path.as_os_str().as_bytes();
        ensure!(
            !raw.is_empty() && !raw.contains(&0),
            "use a nonempty Unix socket address without NUL bytes"
        );
        if let Some(name) = raw.strip_prefix(b"@") {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                #[cfg(target_os = "android")]
                use std::os::android::net::SocketAddrExt;
                #[cfg(target_os = "linux")]
                use std::os::linux::net::SocketAddrExt;
                ensure!(!name.is_empty(), "set an abstract Unix socket name after @");
                let address = SocketAddr::from_abstract_name(name)
                    .context("abstract Unix socket name is too long")?;
                return Ok(Self(address.into()));
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            {
                let _ = name;
                anyhow::bail!("abstract Unix sockets require Linux or Android. Use ./@name for a filesystem socket");
            }
        }
        let address = SocketAddr::from_pathname(base.join(path))
            .context("invalid Unix socket path or path too long")?;
        Ok(Self(address.into()))
    }

    pub async fn connect(&self) -> std::io::Result<UnixStream> {
        UnixStream::connect_addr(&self.0).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_syntax_and_filesystem_base() {
        let base = Path::new("/config");
        let file = Endpoint::new(base, Path::new("./@web")).unwrap();
        assert_eq!(file.0.as_pathname().unwrap(), base.join("@web"));
        for bad in ["", "@", "bad\0name", "@bad\0name"] {
            assert!(Endpoint::new(base, Path::new(bad)).is_err());
        }
        #[cfg(target_os = "linux")]
        {
            assert!(Endpoint::new(base, Path::new("@web"))
                .unwrap()
                .0
                .as_pathname()
                .is_none());
            assert!(Endpoint::new(base, Path::new(&format!("@{}", "a".repeat(108)))).is_err());
        }
    }
}

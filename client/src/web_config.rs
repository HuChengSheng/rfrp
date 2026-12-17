//! Parse and validate the same webServer settings in both client builds.
use anyhow::{ensure, Context, Result};
use rfrp_native::web_auth::Viewer;
use serde::Deserialize;
use std::{net::IpAddr, path::PathBuf};
use tokio_rustls::rustls::pki_types::ServerName;

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebServer {
    pub(crate) addr: String,
    #[serde(rename = "assetsDir")]
    pub(crate) assets_dir: String,
    pub(crate) port: u16,
    pub(crate) user: String,
    pub(crate) password: String,
    #[serde(rename = "rfrpViewer")]
    pub(crate) viewer: Option<Viewer>,
    pub(crate) tls: Option<WebTls>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct WebTls {
    pub(crate) cert_file: PathBuf,
    pub(crate) key_file: PathBuf,
    pub(crate) trusted_ca_file: PathBuf,
    pub(crate) server_name: String,
    use_system_ca: bool,
}

impl WebServer {
    pub fn enabled(&self) -> bool { self.port != 0 }

    pub(crate) fn bind_host(&self) -> &str {
        if self.addr.is_empty() || self.addr.eq_ignore_ascii_case("localhost") { "127.0.0.1" } else { &self.addr }
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(viewer) = &self.viewer {
            viewer.validate(&self.user, &self.password)?;
        }
        if let Some(tls) = &self.tls {
            ensure!(!tls.use_system_ca, "webServer.tls.useSystemCa is only supported in transport.tls");
            ensure!(!tls.cert_file.as_os_str().is_empty() && !tls.key_file.as_os_str().is_empty(),
                    "webServer.tls requires certFile and keyFile");
            if !tls.server_name.is_empty() {
                ServerName::try_from(tls.server_name.as_str()).context("invalid webServer.tls.serverName")?;
            }
        }
        if self.port == 0 { return Ok(()); }
        let host = self.bind_host();
        ServerName::try_from(host).context("invalid webServer.addr")?;
        ensure!(self.tls.is_some() || host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()),
                "the client HTTP management listener requires a loopback address");
        ensure!(!self.user.contains(':'), "invalid webServer Basic authentication username");
        Ok(())
    }
}

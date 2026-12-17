//! Parse and validate the same webServer settings in both gateway builds.
use anyhow::{ensure, Result};
use rfrp_native::web_auth::Viewer;
use serde::Deserialize;
use std::{net::IpAddr, path::PathBuf};

#[derive(Default, Deserialize)]
#[serde(default, rename_all="camelCase", deny_unknown_fields)]
pub struct WebServer {
    addr: String,
    pub(crate) assets_dir: String,
    pub(crate) port: u16,
    pub(crate) user: String,
    pub(crate) password: String,
    #[serde(skip)] pub(crate) password_hash: Option<String>,
    #[serde(rename = "rfrpSessionMinutes")]
    pub(crate) session_minutes: Option<u32>,
    #[serde(rename = "rfrpViewer")]
    pub(crate) viewer: Option<Viewer>,
    pub(crate) tls: Option<WebTls>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all="camelCase", deny_unknown_fields)]
pub(crate) struct WebTls {
    pub(crate) cert_file: PathBuf,
    pub(crate) key_file: PathBuf,
    use_system_ca: bool,
    // The official dashboard listener only uses its certificate and key.
    #[serde(rename = "serverName")] _server_name: String,
    #[serde(rename = "trustedCaFile")] _trusted_ca_file: PathBuf,
}

impl WebServer {
    #[cfg(feature = "standalone")]
    pub fn native(config: Option<&rfrp_native::config::WebConfig>) -> Result<Self> {
        let Some(cfg) = config else { return Ok(Self::default()) };
        let tls = match (&cfg.cert_file, &cfg.key_file) {
            (Some(cert), Some(key)) => Some(WebTls { cert_file:cert.clone(), key_file:key.clone(), ..WebTls::default() }),
            (None, None) => None,
            _ => anyhow::bail!("web requires both cert_file and key_file for HTTPS"),
        };
        let web = Self { addr:cfg.listen.ip().to_string(), port:cfg.listen.port(),
                         session_minutes: cfg.session_minutes,
                         user:cfg.user.clone(), password:cfg.password.clone(), password_hash:cfg.password_hash.clone(), viewer:cfg.viewer.clone(), tls, assets_dir:String::new() };
        web.validate()?;
        Ok(web)
    }
    pub(crate) fn host(&self) -> &str {
        if self.addr.is_empty() || self.addr.eq_ignore_ascii_case("localhost") { "127.0.0.1" } else { &self.addr }
    }
    pub fn validate(&self) -> Result<()> {
        if let Some(viewer) = &self.viewer {
            viewer.validate(&self.user, &self.password)?;
        }
        if let Some(tls) = &self.tls {
            ensure!(!tls.cert_file.as_os_str().is_empty() && !tls.key_file.as_os_str().is_empty(),
                    "webServer.tls requires certFile and keyFile");
            ensure!(!tls.use_system_ca, "webServer.tls.useSystemCa is only supported in frpc transport.tls");
        }
        rfrp_native::web_auth::session_lifetime(self.session_minutes)?;
        if self.port > 0 {
            ensure!(!self.user.contains(':'), "invalid management username");
            if !self.host().parse::<IpAddr>().is_ok_and(|addr| addr.is_loopback()) {
                ensure!(self.tls.is_some() && !self.user.is_empty() && (!self.password.is_empty() || self.password_hash.is_some()),
                        "a non-loopback dashboard requires TLS and management credentials");
            }
        }
        Ok(())
    }
}

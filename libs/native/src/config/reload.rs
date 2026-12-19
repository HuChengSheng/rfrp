//! Names and static guidance are safe for local IPC. Never render source
//! text, credential values, file paths or arbitrary error chains here.
use super::{source, Field, Hint, InvalidChange, ServerConfig, TlsFiles, Transport};
use anyhow::Error;

#[derive(Debug)]
struct Restart(&'static str);

impl std::fmt::Display for Restart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Restart {}

pub(crate) fn restart(field: impl Into<String>) -> Error {
    restart_because(field, "This setting is read at startup")
}

pub(crate) fn restart_because(field: impl Into<String>, reason: &'static str) -> Error {
    Error::new(Restart(reason)).context(Field(field.into()))
}

fn hint(error: &Error) -> Option<&'static str> {
    match error.downcast_ref::<std::io::Error>().map(std::io::Error::kind) {
        Some(std::io::ErrorKind::NotFound) => Some("File not found. Check the path relative to the main configuration and the container mount"),
        Some(std::io::ErrorKind::PermissionDenied) => Some("Permission denied. Check file access and directory traversal as the service user"),
        Some(std::io::ErrorKind::IsADirectory) => Some("Expected a file. Check the mounted file and directory paths"),
        _ => error.downcast_ref::<Hint>().map(|hint| hint.0),
    }
}

pub(crate) fn client_error(error: Error, editing: bool) -> Error {
    let at = source::reload_location(&error).unwrap_or_else(|| "main configuration".into());
    let action = if error.is::<Restart>() {
        Some("This setting is read at startup. Restore it or restart rfrpc to apply it".to_owned())
    } else if error.is::<crate::bandwidth::RestartRequired>() {
        Some(crate::bandwidth::RestartRequired.to_string())
    } else if error.is::<crate::vnet::RestartRequired>() {
        Some(crate::vnet::RestartRequired.to_string())
    } else {
        None
    };
    let message = if let Some(action) = action {
        format!("Cannot reload {at}. {action}. The running configuration remains unchanged.")
    } else if editing {
        let hint = hint(&error).unwrap_or(
            "Check the name, port, target, permissions and conflicts with file mappings",
        );
        format!("Invalid Store change in {at}. {hint}.")
    } else {
        let hint = hint(&error).unwrap_or("Check syntax, field types and enabled reload options");
        format!("Cannot reload {at}. {hint}. Run rfrpc verify -c FILE in the same environment for details. The running configuration remains unchanged.")
    };
    InvalidChange(message).into()
}

/// Only use before publishing a candidate. A lost reply or a failed
/// acknowledgement after publication cannot promise an unchanged configuration.
pub(crate) fn rejected(field: &str, reason: &str, action: &str) -> Error {
    InvalidChange(format!(
        "Configuration reload rejected\n  Field       {field}\n  Reason      {reason}\n  Action      {action}\nThe running configuration remains unchanged."
    )).into()
}

pub(crate) fn tls_error(error: Error) -> Error {
    if error.is::<Restart>() {
        return rejected("gateway_ca_file", "No CA is configured to verify the replacement gateway certificate",
            "Configure gateway_ca_file with the trusted issuer and restart rfrps before using reload tls.");
    }
    let field = error
        .downcast_ref::<Field>()
        .map_or("tls", |f| f.0.as_str());
    rejected(field, hint(&error).unwrap_or("Invalid gateway certificate, key or CA bundle"),
        "Correct the files at the configured paths and run 'rfrps reload tls --dry-run'. Changing paths requires a restart.")
}

pub(crate) fn gateway_error(error: Error) -> Error {
    let at = source::reload_location(&error).unwrap_or_else(|| "main configuration".into());
    if let Some(reason) = error.downcast_ref::<Restart>() {
        return rejected(
            &at,
            reason.0,
            "Restore its running value or restart rfrps to apply the change.",
        );
    }
    if let Some(scope) = error.downcast_ref::<WrongScope>() {
        return rejected(&at, scope.reason, &format!(
            "Set aside edits to other sections, then preview this change with 'rfrps reload {} --dry-run'.",
            scope.command));
    }
    let reason = hint(&error).unwrap_or_else(|| {
        if rfrp_config::diagnostic::parse_location(&error).is_some() {
            "Cannot parse this configuration. Check field names, types and syntax"
        } else {
            "Invalid gateway configuration. Check the file, field values and referenced credentials"
        }
    });
    rejected(&at, reason, "Run 'rfrps verify -c FILE' with the service environment, correct the configuration and retry.")
}

#[derive(Debug)]
pub(crate) struct WrongScope {
    pub command: &'static str,
    pub reason: &'static str,
}

impl std::fmt::Display for WrongScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason)
    }
}

impl std::error::Error for WrongScope {}

fn log_field(
    old: &Option<crate::diagnostics::Settings>,
    new: &Option<crate::diagnostics::Settings>,
) -> &'static str {
    match (old, new) {
        (Some(a), Some(b)) => a.changed_field(b),
        _ => "log",
    }
}

fn tls_field(old: &Option<TlsFiles>, new: &Option<TlsFiles>) -> &'static str {
    match (old, new) {
        (Some(a), Some(b)) if a.mode != b.mode => "tls.mode",
        (Some(a), Some(b)) if a.use_system_ca != b.use_system_ca => "tls.use_system_ca",
        (Some(a), Some(b)) if a.cert_file != b.cert_file => "tls.cert_file",
        (Some(a), Some(b)) if a.key_file != b.key_file => "tls.key_file",
        (Some(a), Some(b)) if a.ca_file != b.ca_file => "tls.ca_file",
        _ => "tls",
    }
}

impl Transport {
    // Check every startup-only option together. The gateway compares the pool
    // ceiling with the active policy, which can change after startup.
    fn startup_change(&self, next: &Self) -> Option<&'static str> {
        let Self {
            protocol,
            encryption,
            multiplex,
            websocket_path,
            source_ip,
            dial_timeout_ms,
            dns_server,
            proxy_from_env,
            proxy,
            udp,
            compression,
            pool_count: _,
        } = self;
        [
            ("transport.protocol", *protocol != next.protocol),
            ("transport.encryption", *encryption != next.encryption),
            ("transport.multiplex", *multiplex != next.multiplex),
            (
                "transport.websocket_path",
                *websocket_path != next.websocket_path,
            ),
            ("transport.source_ip", *source_ip != next.source_ip),
            (
                "transport.dial_timeout_ms",
                *dial_timeout_ms != next.dial_timeout_ms,
            ),
            ("transport.proxy", *proxy != next.proxy),
            (
                "transport.proxy_from_env",
                proxy_from_env.unwrap_or_default() != next.proxy_from_env.unwrap_or_default(),
            ),
            ("transport.dns_server", *dns_server != next.dns_server),
            ("transport.udp", *udp != next.udp),
            ("transport.compression", *compression != next.compression),
        ]
        .into_iter()
        .find_map(|(name, changed)| changed.then_some(name))
    }
}

impl ServerConfig {
    pub(crate) fn startup_change(&self, next: &Self) -> Option<&'static str> {
        if self.listen != next.listen {
            return Some("listen");
        }
        if self.proxy_bind != next.proxy_bind {
            return Some("proxy_bind");
        }
        if self.metrics != next.metrics {
            return Some(if self.metrics.is_some() && next.metrics.is_some() {
                "metrics.listen"
            } else {
                "metrics.enabled"
            });
        }
        match (&self.auth, &next.auth) {
            (Some(a), Some(b)) => {
                if let Some(field) = a.gateway_change(b) {
                    return Some(field);
                }
            }
            (None, None) => {}
            _ => return Some("auth"),
        }
        if let Some(field) = self.transport.startup_change(&next.transport) {
            return Some(field);
        }
        if self.tls != next.tls {
            return Some(tls_field(&self.tls, &next.tls));
        }
        if self.log != next.log {
            return Some(log_field(&self.log, &next.log));
        }
        if self.ssh != next.ssh {
            return Some(match (&self.ssh, &next.ssh) {
                (Some(a), Some(b)) if a.listen != b.listen => "ssh.listen",
                (Some(a), Some(b)) if a.host_key_file != b.host_key_file => "ssh.host_key_file",
                (Some(_), Some(_)) => "ssh.users",
                _ => "ssh",
            });
        }
        if self.web != next.web {
            return Some(match (&self.web, &next.web) {
                (Some(a), Some(b)) if a.listen != b.listen => "web.listen",
                (Some(a), Some(b)) if a.user != b.user => "web.user",
                (Some(a), Some(b)) if a.password != b.password => "web.password",
                (Some(a), Some(b)) if a.password_hash != b.password_hash => "web.password_hash",
                (Some(a), Some(b)) if a.session_minutes != b.session_minutes => {
                    "web.session_minutes"
                }
                (Some(a), Some(b)) if a.cert_file != b.cert_file => "web.cert_file",
                (Some(a), Some(b)) if a.key_file != b.key_file => "web.key_file",
                (Some(a), Some(b)) if a.viewer != b.viewer => "web.viewer",
                _ => "web",
            });
        }
        [
            ("direct_ports", self.direct_ports != next.direct_ports),
            ("port_limits", self.port_limits != next.port_limits),
            (
                "gateway_ca_file",
                self.gateway_ca_file != next.gateway_ca_file,
            ),
            (
                "auto_reload_tls",
                self.auto_reload_tls != next.auto_reload_tls,
            ),
            (
                "accept_backend_reports",
                self.accept_backend_reports != next.accept_backend_reports,
            ),
            (
                "disconnect_on_device_expiry",
                self.disconnect_on_device_expiry != next.disconnect_on_device_expiry,
            ),
            (
                "schema_version",
                self.schema_version.unwrap_or(1) != next.schema_version.unwrap_or(1),
            ),
            (
                "mode",
                self.mode.as_deref().unwrap_or("native")
                    != next.mode.as_deref().unwrap_or("native"),
            ),
        ]
        .into_iter()
        .find_map(|(name, changed)| changed.then_some(name))
    }
}

pub(super) fn client_startup_change(
    old: &super::ClientConfig,
    next: &super::ClientConfig,
) -> Option<&'static str> {
    if old.log != next.log {
        return Some(log_field(&old.log, &next.log));
    }
    if old.tls != next.tls {
        return Some(tls_field(&old.tls, &next.tls));
    }
    old.transport.startup_change(&next.transport)
}

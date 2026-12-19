//! Client diagnostics cross the local IPC and logging boundaries. Only fixed
//! messages and bounded protocol metadata may leave the connection layer.
use super::{Fields, Level, Logger};
use serde::Serialize;
use std::{fmt, io, time::Duration};
use tokio::time::Instant;
use tokio_rustls::rustls::{AlertDescription, CertificateError, Error as TlsError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Failure {
    pub code: &'static str,
    pub hint: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_hop: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(index) = self.proxy_hop {
            write!(f, "proxy hop [{index}] ")?;
        }
        write!(f, "{}", self.hint)?;
        if let Some(status) = self.status {
            write!(f, " (status {status})")?;
        }
        Ok(())
    }
}

impl std::error::Error for Failure {}

impl Failure {
    pub fn registration(reason: &str) -> Self {
        let code = super::rejection(reason);
        let hint = match code {
            "multiplex_disabled" => "gateway disabled multiplexing. Check transport.multiplex on both peers",
            "private_service_denied" => "check [[private_services]] on the gateway for the provider, service name and protocol",
            "private_access_denied" => "check [[access]] and ensure your device is in the matching gateway private_services.allow list",
            "port_not_granted" => "requested port is not granted. Check auth.allow_ports, account allow_ports or the device grant. Control and dashboard ports are reserved",
            "ssh_port_reserved" => "TCP port reserved for SSH. Choose a port outside ssh.listen and ssh.users[].ports",
            "port_unavailable" => "port unavailable. Check proxy_bind, existing listeners and other active mappings",
            "automatic_port_unavailable" => "no free gateway port found for port = 0. Check auth.allow_ports or the device grant, reserved ports and existing listeners",
            "device_online" => "this client identity is already connected. Choose a unique client_id",
            "renewal_required" => "install the renewed device certificate or enable auto_renew_device",
            "session_limit" => "the gateway session limit is reached. Disconnect unused clients",
            "policy_busy" => "gateway policy busy. Wait for the current update to finish and retry",
            "route_not_granted" => "no matching [[routes]] on the gateway. Check client identity, service name, type and port",
            "source_unsupported" => "check proxy_protocol, tunnel TLS and the gateway listener type",
            "route_tls_conflict" => "gateway already terminates visitor TLS. Remove cert_file and key_file from the client service or use SNI passthrough",
            "route_needs_tls" => "gateway passes visitor TLS through. Use a bare host:port for a TLS origin or configure cert_file and key_file on the gateway route or client service",
            "port_reuse" => "remove old port before reusing it. Apply the removal, then assign the port to the new service",
            "standby_busy" => "standby assignment in progress. Wait for it to finish and retry the reload",
            _ => "check gateway logs, mapping names and ports",
        };
        Self::new(code, hint)
    }

    pub fn new(code: &'static str, hint: &'static str) -> Self {
        Self {
            code,
            hint,
            proxy_hop: None,
            status: None,
        }
    }

    pub fn proxy(mut self, index: usize) -> Self {
        self.proxy_hop = Some(index);
        self
    }

    pub fn proxy_response(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn tcp(error: &anyhow::Error, proxy: bool) -> Self {
        if let Some(failure) = error.downcast_ref::<Self>() {
            return *failure;
        }
        let kind = error.downcast_ref::<io::Error>().map(io::Error::kind);
        if proxy {
            return match kind {
                Some(io::ErrorKind::ConnectionRefused) => Self::new("proxy_refused",
                    "connection refused. Check the first proxy address, port and listener"),
                _ => Self::new("proxy_unreachable",
                    "cannot reach the first proxy. Check its address, transport.source_ip and network route"),
            }.proxy(0);
        }
        match kind {
            Some(io::ErrorKind::ConnectionRefused) => Self::new("connection_refused",
                "TCP connection refused. Check server, the rfrps listen port and Docker TCP port publishing"),
            Some(io::ErrorKind::TimedOut) => Self::new("dial_timeout",
                "TCP connection timed out. Check the network route, firewall and server port"),
            Some(io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable) =>
                Self::new("network_unreachable", "Gateway unreachable. Check routing and transport.source_ip"),
            _ => Self::new("tcp_connect", "Cannot connect to gateway. Check server, transport.source_ip and TCP reachability"),
        }
    }

    pub fn tls(error: &io::Error, wss: bool) -> Self {
        let tls = error.get_ref().and_then(|e| e.downcast_ref::<TlsError>());
        match tls {
            Some(TlsError::InvalidCertificate(cert)) => match cert {
                CertificateError::UnknownIssuer => Self::new("tls_unknown_issuer",
                    "TLS handshake failed. Untrusted gateway issuer. Check tls.ca_file or tls.use_system_ca and the gateway certificate chain"),
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } =>
                    Self::new("tls_name_mismatch", if wss {
                        "WSS TLS handshake failed. Set server_name to a DNS name or IP covered by the gateway certificate"
                    } else {
                        "TLS handshake failed. Set server_name to a DNS name or IP covered by the gateway certificate"
                    }),
                CertificateError::Expired | CertificateError::ExpiredContext { .. }
                | CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } =>
                    Self::new("tls_validity", "TLS handshake failed. Check both clocks and the certificate validity dates"),
                _ => Self::new("tls_certificate", "TLS handshake failed. Check gateway certificate usage, chain and configured trust roots"),
            },
            Some(TlsError::NoApplicationProtocol | TlsError::AlertReceived(AlertDescription::NoApplicationProtocol)) =>
                Self::new("tls_protocol", "TLS handshake failed. Check native mode, transport.protocol and automatic versus file TLS on both peers"),
            Some(TlsError::AlertReceived(AlertDescription::CertificateRequired | AlertDescription::BadCertificate
                | AlertDescription::UnknownCA | AlertDescription::CertificateExpired)) =>
                Self::new("tls_client_certificate", "TLS handshake failed. Check the client certificate, key and gateway client CA"),
            _ => Self::new("tls_handshake", if wss {
                "WSS TLS handshake failed. Check server_name, certificate trust and transport.protocol"
            } else {
                "Gateway TLS handshake failed. Check the listener, native mode, transport.protocol and certificate settings on both peers"
            }),
        }
    }

    pub fn login(error: &anyhow::Error, mtls: bool, quic: bool, multiplex: bool) -> Self {
        if error.is::<tokio::time::error::Elapsed>() {
            return Self::new(
                "login_timeout",
                "Gateway login timed out. Check the gateway log, mapping count and network latency",
            );
        }
        if error.is::<serde_json::Error>() {
            return Self::new("login_protocol", "Unexpected gateway login response. Verify native mode and compatible versions on both peers");
        }
        if mtls {
            return Self::new("mtls_login_failed", "mTLS login failed. Check the client CA, account name and leaf certificate fingerprint on rfrps");
        }
        Self::new(
            "login_failed",
            if quic {
                "Native QUIC login failed. Check gateway credentials and device authorization"
            } else if multiplex {
                "Native multiplex login failed. Check the gateway log and use matching native builds of rfrpc and rfrps"
            } else {
                "Gateway closed the login. Check native mode, gateway authorization and matching versions"
            },
        )
    }
}

#[derive(Default)]
pub(crate) struct RetryLog(Option<(Failure, Instant)>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Credentials,
    Connecting,
    Registering,
    Rejected,
    Renewal,
    Online,
}

impl Stage {
    pub fn category(self) -> &'static str {
        match self {
            Self::Credentials => "device_identity_unavailable",
            Self::Connecting => "gateway_connect",
            Self::Registering => "registration_failed",
            Self::Rejected => "registration_rejected",
            Self::Renewal => "device_renewal_rejected",
            Self::Online => "control_closed",
        }
    }

    pub fn failure(self, error: &anyhow::Error) -> Failure {
        error.downcast_ref::<Failure>().copied().unwrap_or_else(|| {
            let hint = match self {
                Self::Connecting => "Gateway connection failed. Check server, transport.protocol and TLS settings",
                Self::Registering | Self::Rejected => "Gateway registration failed. Check the gateway log, permissions and native protocol versions",
                Self::Credentials => "Check the device certificate, private key and trust roots",
                Self::Renewal => "Device certificate renewal rejected. Check issuer, key and certificate directory permissions",
                Self::Online => "Native control session closed. Check the gateway log and tunnel connectivity",
            };
            Failure::new(self.category(), hint)
        })
    }
}

impl RetryLog {
    pub fn warn(&mut self, logger: &Logger, stage: Stage, failure: Failure, retry: bool) {
        if stage == Stage::Online {
            self.0 = None;
        }
        if self
            .0
            .is_some_and(|(prior, at)| prior == failure && at.elapsed() < Duration::from_secs(30))
        {
            return;
        }
        let (event, code) = match stage {
            Stage::Connecting => ("connect_failed", "gateway_connect"),
            Stage::Rejected => ("registration_rejected", failure.code),
            Stage::Credentials => ("diagnostic", "identity_unavailable"),
            _ if retry => ("diagnostic", "session_retry"),
            _ => ("diagnostic", stage.category()),
        };
        let prefix = if stage == Stage::Rejected {
            "registration rejected. "
        } else {
            ""
        };
        if logger.enabled() {
            logger.emit(Level::Warn, event, Fields::code(code), Some(failure));
            if retry && self.0.is_none_or(|(prior, _)| prior != failure) {
                eprintln!("Native session failed. {prefix}{failure}. Retrying. Check rfrpc info for the current state.");
            }
        } else if retry {
            eprintln!("native session ended: {prefix}{failure}. Reconnecting");
        }
        self.0 = Some((failure, Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_do_not_echo_nested_errors() {
        let error = anyhow::anyhow!("sensitive upstream text").context("proxy password");
        for failure in [
            Stage::Connecting.failure(&error),
            Stage::Online.failure(&error),
            Failure::tcp(&error, true),
            Failure::login(&error, true, false, false),
        ] {
            let json = serde_json::to_string(&failure).unwrap();
            assert!(!json.contains("sensitive"));
            assert!(!json.contains("password"));
        }
    }

    #[test]
    fn certificate_errors_are_classified_by_tls_type() {
        for (cert, expected) in [
            (CertificateError::Expired, "tls_validity"),
            (CertificateError::NotValidYet, "tls_validity"),
            (CertificateError::NotValidForName, "tls_name_mismatch"),
            (CertificateError::UnknownIssuer, "tls_unknown_issuer"),
            (CertificateError::BadEncoding, "tls_certificate"),
        ] {
            let error = io::Error::new(
                io::ErrorKind::InvalidData,
                TlsError::InvalidCertificate(cert),
            );
            assert_eq!(Failure::tls(&error, false).code, expected);
        }
    }
}

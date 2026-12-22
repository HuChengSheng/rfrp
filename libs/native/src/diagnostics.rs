//! Native-only event schema. No generic key/value map, credential fields,
//! raw errors, addresses, configuration text or wire tickets are accepted.
use anyhow::Result;
pub use rfrp_config::logging::Level;
use rfrp_config::logging::Log;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

mod connection;
pub(crate) use connection::{Failure, RetryLog, Stage};

#[derive(Default, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Format {
    #[default]
    Json,
    Text,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    to: String,
    level: Level,
    format: Format,
    max_days: i64,
}

impl Settings {
    pub(crate) fn changed_field(&self, next: &Self) -> &'static str {
        if self.to != next.to { "log.to" }
        else if self.level != next.level { "log.level" }
        else if self.format != next.format { "log.format" }
        else if self.max_days != next.max_days { "log.max_days" }
        else { "log" }
    }
}

#[derive(Clone, Default)]
pub struct Logger(Option<Arc<Output>>);

struct Output {
    sink: Log,
    format: Format,
    role: &'static str,
    instance: String,
}

#[derive(Default, Serialize)]
pub struct Fields<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapping_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_target: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_target: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

impl<'a> Fields<'a> {
    pub fn session(run: &'a str) -> Self {
        Self {
            run_id: Some(run),
            ..Self::default()
        }
    }

    pub fn code(code: &'static str) -> Self {
        Self {
            code: Some(code),
            ..Self::default()
        }
    }
}

impl Logger {
    pub fn start(settings: Option<&Settings>, role: &'static str) -> Result<Self> {
        let Some(options) = settings else {
            return Ok(Self::default());
        };
        let mut sink = Log::configured(options.to.clone(), options.level, options.max_days);
        sink.start()?;
        Ok(Self(Some(Arc::new(Output {
            sink,
            role,
            format: options.format,
            instance: format!("{:032x}", rand::random::<u128>()),
        }))))
    }

    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub fn instance(&self) -> Option<&str> {
        self.0.as_ref().map(|out| out.instance.as_str())
    }

    /// Correlate both ends of one high-entropy work assignment without
    /// recording or changing the one-use ticket on the wire.
    pub(crate) fn flow_id(&self, ticket: &str) -> Option<String> {
        use sha2::{Digest, Sha256};
        self.0.as_ref().map(|_| {
            let digest = Sha256::new()
                .chain_update(b"rfrp/log/flow/v1\0")
                .chain_update(ticket.as_bytes())
                .finalize();
            hex::encode(&digest[..16])
        })
    }

    pub fn snapshot(&self) -> Value {
        let Some(out) = &self.0 else {
            return Value::Null;
        };
        let (queued, dropped, write_errors) = out.sink.counters();
        json!({
            "instance_id":out.instance, "format":out.format, "level":out.sink.level(),
            "destination":if out.sink.destination() == "console" { "console" } else { "file" },
            "max_days":out.sink.max_days(), "queued":queued, "dropped":dropped, "write_errors":write_errors,
        })
    }

    pub fn event(&self, level: Level, event: &'static str, fields: Fields<'_>) {
        self.emit(level, event, fields, None);
    }

    fn emit(&self, level: Level, event: &'static str, mut fields: Fields<'_>, failure: Option<Failure>) {
        let Some(out) = &self.0 else { return };
        if level < out.sink.level() {
            return;
        }
        // Only emit session identifiers with the native gateway's ID shape.
        // Other peers may provide arbitrary strings in the Ready frame.
        fields.run_id = fields
            .run_id
            .filter(|id| id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()));
        out.sink.structured(level, || {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let mut values =
                serde_json::to_value(&fields).expect("native event fields are serializable");
            values["event"] = event.into();
            if let Some(failure) = failure {
                values["failure"] = json!(failure);
            }
            values["instance_id"] = out.instance.as_str().into();
            values["role"] = out.role.into();
            values["level"] = json!(level);
            values["timestamp_ms"] = timestamp.into();
            let line = values.to_string();
            // No global subscriber is installed. Embedders can subscribe to
            // exactly the same sanitized event as the configured file sink.
            macro_rules! publish {
                ($severity:expr) => {
                    tracing::event!(target: "rfrp::native", $severity, event, role = out.role,
                        instance_id = %out.instance, record = %line)
                };
            }
            match level {
                Level::Trace => publish!(tracing::Level::TRACE),
                Level::Debug => publish!(tracing::Level::DEBUG),
                Level::Info => publish!(tracing::Level::INFO),
                Level::Warn => publish!(tracing::Level::WARN),
                Level::Error => publish!(tracing::Level::ERROR),
            }
            match out.format {
                Format::Json => line,
                Format::Text => values
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            }
        });
    }

    pub fn info(&self, event: &'static str, fields: Fields<'_>) {
        self.event(Level::Info, event, fields);
    }
    pub fn warn(&self, event: &'static str, fields: Fields<'_>) {
        self.event(Level::Warn, event, fields);
    }

    pub(crate) fn diagnostic(&self, code: &'static str, text: std::fmt::Arguments<'_>) {
        if self.enabled() {
            self.warn("diagnostic", Fields::code(code));
        } else {
            eprintln!("{text}");
        }
    }
}

/// Classify only known rejection reasons, never copy a peer-supplied message.
pub(crate) fn rejection(reason: &str) -> &'static str {
    match reason {
        "native multiplexing disabled" => "multiplex_disabled",
        "requested port is not granted" => "port_not_granted",
        "TCP port reserved for SSH" => "ssh_port_reserved",
        "no port available for automatic assignment" => "automatic_port_unavailable",
        "private access not granted" => "private_access_denied",
        "private service not granted" => "private_service_denied",
        "no matching gateway route" => "route_not_granted",
        "visitor TLS already terminated on gateway" => "route_tls_conflict",
        "visitor TLS requires termination" => "route_needs_tls",
        "invalid source metadata request" => "source_unsupported",
        "device already connected" => "device_online",
        "device renewal required" => "renewal_required",
        "gateway session limit reached" => "session_limit",
        "gateway policy busy" | "port update in progress" => "policy_busy",
        "standby assignment in progress" => "standby_busy",
        "remove old port before reusing" => "port_reuse",
        s if s.starts_with("cannot bind service port ") => "port_unavailable",
        _ => "registration_rejected",
    }
}

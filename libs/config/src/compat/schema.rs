//! Official field names generated from frp v0.72.0 configuration types.
//! An official field without a Rust implementation reaches the typed decoder
//! and fails there, even in permissive mode.
use super::Role;
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::Value;
use std::{collections::BTreeMap, sync::LazyLock};

pub(super) type Fields = BTreeMap<String, String>;
pub(super) fn store_entry(value: &mut Value, visitor: bool) -> Result<()> {
    let shape = if visitor { "TypedVisitorConfig" } else { "TypedProxyConfig" };
    visit(value, shape, false, "store", true).map(drop)
}
pub(super) static SCHEMA: LazyLock<BTreeMap<String, Fields>> = LazyLock::new(|| {
    let mut schema: BTreeMap<String, Fields> = serde_json::from_str(include_str!("fields-v0.72.0.json"))
        .expect("invalid embedded frp field table");
    // Keep the generated official table intact. The extension applies to
    // management listeners on either side, never to metricsServer.
    schema.get_mut("WebServerConfig").unwrap().insert("rfrpViewer".into(), "WebViewer".into());
    schema.get_mut("WebServerConfig").unwrap().insert("rfrpSessionMinutes".into(), String::new());
    schema.insert("WebViewer".into(), Fields::from([
        ("user".into(), String::new()), ("password".into(), String::new()),
    ]));
    // Local visitor policy only. Never put this extension on the frp wire.
    schema.get_mut("XTCPVisitorConfig").unwrap().insert("rfrpFastFallback".into(), String::new());
    schema.get_mut("XTCPVisitorConfig").unwrap().insert("rfrpAdaptiveFallback".into(), String::new());
    schema.get_mut("XTCPVisitorConfig").unwrap().insert("rfrpServerFirst".into(), String::new());
    schema.get_mut("XTCPVisitorConfig").unwrap().insert("rfrpRelayOnly".into(), String::new());
    schema.get_mut("XTCPVisitorConfig").unwrap().insert("rfrpPeerTimeout".into(), String::new());
    schema.get_mut("XTCPProxyConfig").unwrap().insert("rfrpPeerTimeout".into(), String::new());
    schema.get_mut("NatTraversalConfig").unwrap().insert("rfrpPeerEndpoint".into(), String::new());
    schema.get_mut("NatTraversalConfig").unwrap().insert("rfrpLearnPeerPort".into(), String::new());
    schema.get_mut("NatTraversalConfig").unwrap().insert("rfrpPeerChallenge".into(), String::new());
    schema.get_mut("NatTraversalConfig").unwrap().insert("rfrpMultiListen".into(), String::new());
    schema.get_mut("NatTraversalConfig").unwrap().insert("rfrpStunThird".into(), String::new());
    schema.get_mut("HTTPProxyPluginOptions").unwrap().insert("rfrpBackendCAFile".into(), String::new());
    for shape in ["HTTP2HTTPPluginOptions", "HTTPS2HTTPPluginOptions",
                  "HTTP2HTTPSPluginOptions", "HTTPS2HTTPSPluginOptions"] {
        let fields = schema.get_mut(shape).unwrap();
        fields.insert("rfrpBackendHTTP2".into(), String::new());
        fields.insert("rfrpBackendCAFile".into(), String::new());
    }
    schema.get_mut("ClientConfig").unwrap().insert("rfrpLocalStatus".into(), String::new());
    schema.get_mut("ClientConfig").unwrap().insert("rfrpStunRetry".into(), String::new());
    schema.get_mut("ClientConfig").unwrap().insert("rfrpStunSecondary".into(), String::new());
    schema.get_mut("ClientConfig").unwrap().insert("rfrpMaxSudpSourcesPerClient".into(), String::new());
    schema.get_mut("SUDPVisitorConfig").unwrap().insert("rfrpMaxSources".into(), String::new());
    schema.insert("DatagramLimits".into(), ["maxSources", "maxQueuedPackets", "maxQueuedBytes"]
        .into_iter().map(|k| (k.into(), String::new())).collect());
    for shape in ["ClientConfig", "UDPProxyConfig", "SUDPProxyConfig"] {
        schema.get_mut(shape).unwrap().insert("rfrpDatagramLimits".into(), "DatagramLimits".into());
    }
    schema.get_mut("ClientConfig").unwrap().insert("rfrpReportBackends".into(), String::new());
    schema.get_mut("ServerConfig").unwrap().insert("rfrpAcceptBackendReports".into(), String::new());
    schema.get_mut("ServerConfig").unwrap().insert("rfrpH2WebSocket".into(), String::new());
    schema.get_mut("ServerConfig").unwrap().insert("rfrpGatewayCAFile".into(), String::new());
    schema.get_mut("ServerConfig").unwrap().insert("rfrpVhostTLS".into(), "VhostTLS".into());
    schema.insert("VhostTLS".into(), ["port", "serverNames", "certFile", "keyFile"]
        .into_iter().map(|key| (key.into(), String::new())).collect());
    // Local gateway resource limits, independent of frps maxPortsPerClient.
    for key in ["rfrpMaxProxies", "rfrpMaxProxiesPerClient",
                "rfrpMaxUdpSourcesPerProxy", "rfrpMaxUdpSourcesPerClient"] {
        schema.get_mut("ServerConfig").unwrap().insert(key.into(), String::new());
    }
    schema
});

pub(super) fn normalize(value: &mut Value, role: Role, strict: bool) -> Result<bool> {
    let root = match role {
        Role::Client => "ClientConfig",
        Role::Server => "ServerConfig",
    };
    visit(value, root, strict, "config", false)
}

// Go's encoding/json matches an exact name first, then Unicode simple folding.
// These are the only non-ASCII characters in a fold class containing ASCII.
pub(super) fn matches_field(candidate: &str, canonical: &str) -> bool {
    if candidate.is_ascii() {
        return candidate.eq_ignore_ascii_case(canonical);
    }
    candidate.chars().map(|c| match c {
        'K' => 'k',
        'ſ' => 's',
        c => c.to_ascii_lowercase(),
    }).eq(canonical.chars().map(|c| c.to_ascii_lowercase()))
}

// The Go decoder checks the shape of every entry before merging sources.
// Only selected routes require a runnable port, plugin path or protocol.
// Only validate leaf types here. The active route supplies runtime defaults.
fn route_leaf(field: &str, value: &Value, path: &str) -> Result<()> {
    if value.is_null() { return Ok(()); }
    let (valid, expected) = match field {
        "enabled" | "keepTunnelOpen" | "useEncryption" | "useCompression" | "enableHTTP2" | "rfrpBackendHTTP2"
        | "disableAssistedAddrs" | "rfrpFastFallback" | "rfrpAdaptiveFallback" | "rfrpServerFirst" | "rfrpRelayOnly" | "rfrpLearnPeerPort" | "rfrpMultiListen"
        | "rfrpPeerChallenge" => (value.is_boolean(), "boolean"),
        "localPort" | "remotePort" | "bindPort" | "intervalSeconds" | "maxFailed" | "timeoutSeconds"
        | "fallbackTimeoutMs" | "maxRetriesAnHour" | "minRetryInterval" | "rfrpPeerTimeout" | "rfrpMaxSources" => (value.is_i64(), "integer"),
        "customDomains" | "locations" | "allowUsers" => (
            value.as_array().is_some_and(|a| a.iter().all(Value::is_string)), "array of strings"),
        "annotations" | "metadatas" | "set" => (
            value.as_object().is_some_and(|m| m.values().all(Value::is_string)), "map of strings"),
        "bandwidthLimit" => (
            value.as_str().is_some_and(|s| s.parse::<super::BandwidthLimit>().is_ok()), "bandwidth quantity"),
        _ => (value.is_string(), "string"),
    };
    ensure!(valid, "expected {expected} at {path}.{field}");
    Ok(())
}

// A null in a Go []string occupies a slot with the zero value. In particular
// start: [null] must not become an empty list (which enables all proxies).
// Never apply this to slices of structs, numeric ranges or Rust extensions.
fn string_list_defaults(shape: &str, field: &str, value: &mut Value) -> bool {
    let list = match field {
        "start" | "includes" => shape == "ClientConfig",
        "args" => shape == "ExecSource",
        "ops" => shape == "HTTPPluginOptions",
        "customDomains" | "locations" | "allowUsers" => true,
        _ => false,
    };
    if !list { return false; }
    let Some(values) = value.as_array_mut() else { return false };
    let mut changed = false;
    for member in values.iter_mut().filter(|v| v.is_null()) {
        *member = Value::String(String::new());
        changed = true;
    }
    changed
}

// A null member of a Go string/bool map still contributes its key. Metadata
// and header keys are arbitrary user data, not schema fields.
fn map_defaults(field: &str, value: &mut Value) -> bool {
    let boolean = match field {
        "featureGates" => true,
        "metadatas" | "annotations" | "additionalEndpointParams" | "set" => false,
        _ => return false,
    };
    let Some(map) = value.as_object_mut() else { return false };
    let mut changed = false;
    for entry in map.values_mut().filter(|v| v.is_null()) {
        *entry = if boolean { Value::Bool(false) } else { Value::String(String::new()) };
        changed = true;
    }
    changed
}

// Only remove members after resolving aliases. Otherwise a null member can
// hide a case collision (for example, tcpMux and TCPMUX in the same object).
// Array entries are never removed, so an invalid route or range stays invalid.
fn apply_defaults(object: &mut serde_json::Map<String, Value>, shape: &str, path: &str) -> Result<bool> {
    let before = object.len();
    object.retain(|_, value| !value.is_null());
    match shape {
        "ClientConfig" | "ServerConfig" => {
            // APIMetadata is descriptive. The launch target and wireProtocol
            // remain the only compatibility/version selectors.
            if let Some(version) = object.remove("version") {
                ensure!(version.is_string(), "expected string at {path}.version");
            }
        }
        "TLSServerConfig" => {
            // Go embeds the common TLS struct. Only the dialing client uses SNI.
            if let Some(name) = object.remove("serverName") {
                ensure!(name.is_string(), "expected string at {path}.serverName");
            }
        }
        "WebServerConfig" => {
            if let Some(assets) = object.get("assetsDir") {
                ensure!(assets.is_string(), "expected string at {path}.assetsDir");
            }
            if let Some(profiling) = object.remove("pprofEnable") {
                ensure!(profiling == false, "use metricsServer.pprofEnable instead of {path}.pprofEnable");
            }
        }
        _ => {}
    }
    Ok(object.len() != before)
}

fn visit(value: &mut Value, shape: &str, strict: bool, path: &str, route: bool) -> Result<bool> {
    let route_entry = matches!(shape, "TypedProxyConfig" | "TypedVisitorConfig");
    let route = route || route_entry;
    ensure!(!route_entry || !value.is_null(), "expected object at {path}");
    if shape == "WebViewer" {
        ensure!(value.is_object(), "expected viewer credentials at {path}");
    }
    if shape.is_empty() || value.is_null() { return Ok(false); }
    if let Some(element) = shape.strip_prefix("[]") {
        let mut changed = false;
        for (index, item) in value.as_array_mut().with_context(|| format!("expected array at {path}"))?.iter_mut().enumerate() {
            changed |= visit(item, element, strict, &format!("{path}[{index}]"), route)?;
        }
        return Ok(changed);
    }

    let object = value.as_object_mut().with_context(|| format!("expected object at {path}"))?;
    let mut fields = &SCHEMA[shape];
    let mut cleartext_origin = false;
    if shape.starts_with("Typed") {
        let kind = object.iter().find(|(key, _)| matches_field(key, "type"))
            .and_then(|(_, v)| v.as_str()).with_context(|| format!("missing or invalid {path}.type"))?;
        let variant = fields.get(kind).with_context(|| format!("unsupported type at {path}.type"))?;
        cleartext_origin = matches!(variant.as_str(), "HTTP2HTTPPluginOptions" | "HTTPS2HTTPPluginOptions");
        fields = &SCHEMA[variant];
    }
    let mut changed = false;
    for (key, mut child) in std::mem::take(object) {
        let field = fields.get_key_value(&key)
            .or_else(|| fields.iter().find(|(canonical, _)| matches_field(&key, canonical)));
        let Some((canonical, child_shape)) = field else {
            ensure!(!strict, "unknown field {:?} at {path}", key);
            changed = true;
            continue;
        };
        changed |= key != *canonical;
        if cleartext_origin && canonical == "rfrpBackendCAFile" {
            return Err(anyhow!("rfrpBackendCAFile requires an HTTPS backend"));
        }
        if child.is_null() && (canonical.starts_with("rfrp") || matches!(shape, "WebViewer" | "DatagramLimits")) {
            return Err(anyhow!("null is not allowed at {path}.{canonical}"));
        }
        if shape == "DatagramLimits" {
            ensure!(child.as_u64().is_some_and(|n| n > 0), "expected a positive integer at {path}.{canonical}");
        } else {
            changed |= map_defaults(canonical, &mut child);
            changed |= string_list_defaults(shape, canonical, &mut child);
            if !child_shape.is_empty() {
                changed |= visit(&mut child, child_shape, strict, &format!("{path}.{canonical}"), route)?;
            } else if route {
                route_leaf(canonical, &child, path)?;
            }
        }
        if object.insert(canonical.clone(), child).is_some() {
            return Err(anyhow!("conflicting spellings of {path}.{canonical}"));
        }
    }
    changed |= apply_defaults(object, shape, path)?;
    Ok(changed)
}

//! Match the v0.72.0 management view while leaving the stored document intact.
use super::Kind;
use serde_json::{json, Value};

// Go's omitempty drops scalar zeroes and empty maps/slices, but it emits
// value-typed structs. Map entries (metadata, annotations, and headers)
// are user data, so only prune known struct fields, never map contents.
fn omit_empty_fields(block: &mut Value) {
    if let Some(fields) = block.as_object_mut() {
        fields.retain(|key, value| match value {
            Value::Null => false,
            Value::Bool(false) => matches!(key.as_str(), "enabled" | "enableHTTP2" | "rfrpFastFallback" | "rfrpAdaptiveFallback" | "rfrpServerFirst" | "rfrpRelayOnly"),
            Value::Number(n) => n.as_i64() != Some(0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty() || key == "natTraversal",
            _ => true,
        });
    }
}

fn object<'a>(block: &'a mut Value, key: &str) -> &'a mut Value {
    if !block[key].is_object() { block[key] = json!({}); }
    &mut block[key]
}

fn default_field(block: &mut Value, key: &str, value: Value) {
    if block[key].is_null() { block[key] = value; }
}

pub(crate) fn definition(raw: &Value, kind: Kind, active: bool) -> Value {
    let mut block = raw.clone();
    omit_empty_fields(&mut block);
    let typ = block["type"].as_str().unwrap_or_default().to_owned();
    if let Some(plugin) = block.get_mut("plugin").filter(|p| p.is_object()) {
        omit_empty_fields(plugin);
        match plugin["type"].as_str() {
            Some("https2http" | "https2https" | "http2http" | "http2https") => {
                if active && matches!(plugin["type"].as_str(), Some("https2http" | "https2https")) {
                    default_field(plugin, "enableHTTP2", true.into());
                }
                omit_empty_fields(object(plugin, "requestHeaders"));
            }
            _ => {}
        }
    } else { block["plugin"] = Value::Null; }
    if let Some(nat) = block.get_mut("natTraversal") { omit_empty_fields(nat); }
    let transport = object(&mut block, "transport");
    omit_empty_fields(transport);
    match kind {
        Kind::Proxy => {
            let bandwidth = transport["bandwidthLimit"].as_str().unwrap_or("").trim().to_owned();
            transport["bandwidthLimit"] = bandwidth.into();
            if active {
                default_field(transport, "bandwidthLimitMode", "client".into());
                default_field(&mut block, "localIP", "127.0.0.1".into());
            }
            let balance = object(&mut block, "loadBalancer");
            omit_empty_fields(balance);
            default_field(balance, "group", "".into());
            let health = object(&mut block, "healthCheck");
            omit_empty_fields(health);
            default_field(health, "type", "".into());
            default_field(health, "intervalSeconds", 0.into());
            if typ == "http" {
                for field in ["requestHeaders","responseHeaders"] { omit_empty_fields(object(&mut block, field)); }
            }
        }
        Kind::Visitor if active => {
            default_field(&mut block, "bindAddr", "127.0.0.1".into());
            if typ == "xtcp" {
                default_field(&mut block, "protocol", "quic".into());
                default_field(&mut block, "minRetryInterval", 90.into());
                default_field(&mut block, "maxRetriesAnHour", 8.into());
                default_field(&mut block, "fallbackTimeoutMs", 1000.into());
            }
        }
        Kind::Visitor => {}
    }
    json!({"name":block["name"],"type":typ,(typ):block})
}

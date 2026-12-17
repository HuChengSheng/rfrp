//! Review a rendered document before normalization, source selection and
//! defaults. Never treat arbitrary map keys as schema field names.
use super::{schema::{matches_field, Fields, SCHEMA}, Role};
use serde_json::Value;
use std::{collections::BTreeMap, sync::LazyLock};

static OFFICIAL: LazyLock<BTreeMap<String, Fields>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("fields-v0.72.0.json")).expect("invalid official field table")
});
const MAX_DETAILS: usize = 64;

#[derive(Default)]
pub struct UpstreamCheck {
    details: Vec<String>,
    issues: usize,
    includes: usize,
    stores: usize,
}

fn lookup<'a>(fields: &'a Fields, key: &str) -> Option<(&'a String, &'a String)> {
    fields.get_key_value(key).or_else(|| fields.iter().find(|(name,_)| matches_field(key,name)))
}

impl UpstreamCheck {
    fn issue(&mut self, parent: &str, field: &str) {
        self.issues += 1;
        if self.details.len() < MAX_DETAILS {
            self.details.push(format!("{parent}.{field}"));
        }
    }

    pub(super) fn legacy_route(&mut self, value: &Value, visitor: bool, enabled: bool, index: usize) {
        let source = if enabled { "main" } else { "inactive" };
        let (collection, shape) = if visitor {
            ("visitors", "TypedVisitorConfig")
        } else {
            ("proxies", "TypedProxyConfig")
        };
        let path = format!("{source}.{collection}[{index}]");
        // Modern support does not imply the legacy converter supplies
        // plugin options. Only print known literals, never a section name.
        let unsupported = match value["plugin"]["type"].as_str() {
            Some("http2http") => Some("type (legacy INI http2http, migrate to TOML, JSON or YAML)"),
            Some("tls2raw") => Some("type (legacy INI tls2raw, migrate to TOML, JSON or YAML)"),
            Some("virtual_net") => Some("type (legacy INI virtual_net, migrate to TOML, JSON or YAML)"),
            _ => None,
        };
        if let Some(field) = unsupported {
            self.issue(&format!("{path}.plugin"), field);
        }
        self.visit(value, shape, &path);
    }

    pub(super) fn document(&mut self, value: &Value, role: Role, fragment: bool) {
        let root = match role { Role::Server => "ServerConfig", Role::Client => "ClientConfig" };
        if fragment {
            let label = format!("include[{}]", self.includes);
            self.includes += 1;
            self.visit(value, root, &label);
        } else {
            self.visit(value, root, "main");
        }
    }

    pub fn store(&mut self, value: &Value) {
        self.stores += 1;
        let Some(doc) = value.as_object() else { return };
        for (key, items) in doc {
            if matches_field(key, "proxies") {
                self.visit(items, "[]TypedProxyConfig", "store.proxies");
            } else if matches_field(key, "visitors") {
                self.visit(items, "[]TypedVisitorConfig", "store.visitors");
            } else {
                self.issue("store", "<unknown>");
            }
        }
    }

    fn visit(&mut self, value: &Value, shape: &str, path: &str) {
        if shape.is_empty() || value.is_null() { return; }
        if let Some(element) = shape.strip_prefix("[]") {
            if let Some(items) = value.as_array() {
                for (i, item) in items.iter().enumerate() {
                    self.visit(item, element, &format!("{path}[{i}]"));
                }
            }
            return;
        }
        let Some(object) = value.as_object() else { return };
        let shape = if shape.starts_with("Typed") {
            let kind = object.iter().find(|(key, _)| matches_field(key, "type"))
                .and_then(|(_, value)| value.as_str());
            let Some(variant) = kind.and_then(|k| OFFICIAL[shape].get(k)) else {
                self.issue(path, "type");
                return;
            };
            variant.as_str()
        } else { shape };
        for (key, child) in object {
            if let Some((name, next)) = lookup(&OFFICIAL[shape], key) {
                if !next.is_empty() {
                    self.visit(child, next, &format!("{path}.{name}"));
                }
            } else {
                // Arbitrary unknown keys may themselves be template secrets.
                let field = lookup(&SCHEMA[shape], key).map_or("<unknown>", |(s,_)| s.as_str());
                self.issue(path, field);
            }
        }
    }

    pub(crate) fn finish(self, validated: bool) -> anyhow::Result<()> {
        let version = crate::FRP_TARGET;
        if self.issues != 0 {
            for detail in &self.details { eprintln!("frp v{version} unsupported field  {detail}"); }
            if self.issues > self.details.len() {
                eprintln!("{} additional fields omitted", self.issues - self.details.len());
            }
            anyhow::bail!("{} fields require review before switching to frp v{version}", self.issues);
        }
        anyhow::ensure!(validated, "local validation failed. Run verify without --upstream for details");
        println!("Checked frp v{version} fields in main, {} includes and {} Store files", self.includes, self.stores);
        Ok(())
    }
}

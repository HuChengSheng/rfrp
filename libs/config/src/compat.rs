//! File decoding shared by compatibility mode on both peers and include fragments.
use anyhow::{anyhow, Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{fs, path::Path};

mod keepalive;
mod annotations;
mod bandwidth;
mod credential;
mod flags;
pub use flags::{flag_list, flag_pairs};
mod includes;
mod legacy;
pub mod migrate;
mod schema;
mod upstream;
pub use upstream::UpstreamCheck;
mod yaml;
/// Apply the pinned client field table to a single flat Store definition.
pub fn normalize_store_entry(entry: &mut Value, visitor: bool) -> Result<()> {
    schema::store_entry(entry, visitor)
}

/// Proxies, visitors and any additional top-level fields in the Store.
pub type StoreCollections = (Vec<Value>, Vec<Value>, serde_json::Map<String, Value>);

/// Use the same Go field matching for the Store container as for its entries.
/// Preserve unknown top-level members when another entry is saved.
pub fn store_collections(doc: Value) -> Result<StoreCollections> {
    let Value::Object(mut fields) = doc else { anyhow::bail!("expected Store object") };
    let mut take = |field: &str| -> Result<Vec<Value>> {
        let mut aliases = fields.keys().filter(|key| schema::matches_field(key, field));
        let Some(key) = aliases.next().cloned() else { return Ok(Vec::new()); };
        anyhow::ensure!(aliases.next().is_none(), "conflicting spellings of Store {field}");
        match fields.remove(&key) {
            Some(Value::Array(items)) => Ok(items),
            Some(Value::Null) => Ok(Vec::new()),
            _ => anyhow::bail!("expected array in Store {field}"),
        }
    };
    Ok((take("proxies")?, take("visitors")?, fields))
}

/// Strict validation for a programmatically supplied frpc document, without
/// expanding templates in literal values.
pub fn normalize_client_config(document: &mut Value) -> Result<()> {
    schema::normalize(document, Role::Client, true).map(drop)
}
mod template;

/// Parse a signed, base-zero integer as used by go-ini and pflag.
pub fn go_integer(raw: &str) -> Result<i64> {
    let unsigned = raw.strip_prefix(['-', '+']).unwrap_or(raw);
    let (digits, radix) = match unsigned.as_bytes() {
        [b'0', b'x' | b'X', ..] => (&unsigned[2..], 16),
        [b'0', b'o' | b'O', ..] => (&unsigned[2..], 8),
        [b'0', b'b' | b'B', ..] => (&unsigned[2..], 2),
        [b'0', ..] => (unsigned, 8),
        _ => (unsigned, 10),
    };
    let digits = if digits.len() < unsigned.len() { digits.strip_prefix('_').unwrap_or(digits) } else { digits };
    anyhow::ensure!(digits.split('_').all(|part| !part.is_empty() && part.chars().all(|c| c.is_digit(radix))),
        "invalid integer");
    let magnitude = i128::from_str_radix(&digits.replace('_', ""), radix).context("invalid integer")?;
    Ok(i64::try_from(if raw.starts_with('-') { -magnitude } else { magnitude })?)
}
pub use includes::files as include_files;
pub use legacy::Role;
pub use credential::{read_token_file, AuthorizedExec, ConfigOptions, ExecPolicy, ExecSource};
pub use bandwidth::{BandwidthLimit, BandwidthLimitMode};
pub use annotations::validate_annotations;
pub use keepalive::TcpKeepalive;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(transparent)]
pub struct TcpMuxKeepalive(Option<i64>);

impl TcpMuxKeepalive {
    pub fn validate(self) -> Result<()> {
        // Go converts seconds to signed nanoseconds. Negative intervals would
        // immediately trigger another ping after every reply.
        const MAX_SECONDS: i64 = i64::MAX / 1_000_000_000;
        anyhow::ensure!((0..=MAX_SECONDS).contains(&self.0.unwrap_or_default()),
            "transport.tcpMuxKeepaliveInterval must be between 0 and {MAX_SECONDS} seconds");
        Ok(())
    }

    pub fn interval(self) -> std::time::Duration {
        let seconds = self.0.filter(|value| *value > 0).unwrap_or(30);
        std::time::Duration::from_secs(seconds as u64)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub enum AuthScope {
    HeartBeats,
    NewWorkConns,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AuthConfig<T> {
    method: Option<String>,
    #[serde(default)]
    pub additional_scopes: Vec<AuthScope>,
    #[serde(default, deserialize_with = "inline_token")]
    pub token: Vec<u8>,
    token_source: Option<TokenSource>,
    #[serde(skip)]
    startup_exec: Option<AuthorizedExec>,
    pub oidc: Option<T>,
}

fn inline_token<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<Vec<u8>, D::Error> {
    String::deserialize(input).map(String::into_bytes)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum TokenSource {
    File { file: FileSource },
    Exec { exec: ExecSource },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSource {
    pub path: std::path::PathBuf,
}

impl<T> AuthConfig<T> {
    pub fn method(&self) -> &str {
        self.method.as_deref().filter(|m| !m.is_empty()).unwrap_or("token")
    }
    pub fn has_startup_token(&self) -> bool {
        self.startup_exec.is_some() || !self.token.is_empty()
    }
    /// Before startup a configured exec source is still pending. Once loaded,
    /// check the resolved bytes, including an empty file or helper response.
    pub fn token_warning(&self) -> Option<&'static str> {
        (self.method() == "token" && !self.has_startup_token()).then_some(
            "frp token authentication uses an empty token. Set a nonempty auth.token or auth.tokenSource before deployment."
        )
    }
    /// Route reload validates source settings without touching live credentials.
    pub fn validate_source(&self, policy: ExecPolicy) -> Result<()> {
        self.check_source(policy).map(drop)
    }

    fn check_source(&self, policy: ExecPolicy) -> Result<Option<AuthorizedExec>> {
        anyhow::ensure!(
            matches!(self.method(), "token" | "oidc"),
            "auth.method must be token or oidc"
        );
        if self.method() == "oidc" {
            anyhow::ensure!(self.token_source.is_none(), "auth.tokenSource requires token authentication");
            anyhow::ensure!(self.oidc.is_some(), "auth.method=oidc requires auth.oidc settings");
            return Ok(None);
        }
        if let Some(source) = &self.token_source {
            anyhow::ensure!(
                self.token.is_empty(),
                "cannot specify both auth.token and auth.tokenSource"
            );
            match source {
                TokenSource::Exec { exec } => return exec.authorize(policy).map(Some),
                TokenSource::File { file } => anyhow::ensure!(
                    !file.path.as_os_str().is_empty(),
                    "auth.tokenSource.file.path cannot be empty"
                ),
            }
        }
        Ok(None)
    }

    /// Resolve only at service startup or offline verify. Consume the
    /// source only after success so a failed read cannot become an empty key.
    pub fn resolve(&mut self, policy: ExecPolicy) -> Result<()> {
        let helper = self.check_source(policy)?;
        if let Some(TokenSource::File { file }) = &self.token_source {
            self.token = read_token_file(&file.path).context("reading auth.tokenSource file")?;
        }
        if helper.is_some() { self.startup_exec = helper; }
        self.token_source = None;
        Ok(())
    }

    /// Offline verify stops after validation. Only a service startup calls this.
    pub async fn load_startup_token(&mut self) -> Result<()> {
        self.load_startup_token_until(std::future::pending()).await
    }

    pub async fn load_startup_token_until(&mut self, stop: impl std::future::Future<Output = ()>) -> Result<()> {
        if let Some(helper) = &self.startup_exec {
            self.token = helper.read_until(stop).await?;
            self.startup_exec = None;
        }
        Ok(())
    }
}

// Go strings.TrimSpace treats invalid UTF-8 bytes as non-whitespace.
// Only the valid text at each edge can contribute whitespace.
pub fn trim_file_token(input: &[u8]) -> &[u8] {
    let prefix = input.utf8_chunks().next().map_or("", |c| c.valid());
    let rest = &input[prefix.len() - prefix.trim_start().len()..];
    let suffix = rest
        .utf8_chunks()
        .last()
        .filter(|c| c.invalid().is_empty())
        .map_or("", |c| c.valid());
    &rest[..rest.len() - (suffix.len() - suffix.trim_end().len())]
}

pub fn read_client_include<T: DeserializeOwned>(path: &Path, strict: bool) -> Result<T> {
    read_include_checked(path, strict, None)
}

pub fn read_include_checked<T: DeserializeOwned>(path: &Path, strict: bool, audit: Option<&mut UpstreamCheck>) -> Result<T> {
    let input = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    decode(input, path, Role::Client, strict, audit, true)
}

pub fn read_root<T: DeserializeOwned>(path: &Path, role: Role, strict: bool) -> Result<T> {
    read_root_checked(path, role, strict, None)
}

pub fn read_root_checked<T: DeserializeOwned>(path: &Path, role: Role, strict: bool, audit: Option<&mut UpstreamCheck>) -> Result<T> {
    let input = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    if legacy::detected(&input) {
        let input = template::render(input, path, true)?;
        let value = legacy::convert(&input, role, audit)
            .with_context(|| format!("reading legacy INI {}", path.display()))?;
        return serde_json::from_value(value)
            .map_err(|_| anyhow!("invalid legacy INI configuration fields in {}", path.display()));
    }
    decode(input, path, role, strict, audit, false)
}

fn decode<T: DeserializeOwned>(source: String, path: &Path, role: Role, strict: bool,
                              mut audit: Option<&mut UpstreamCheck>, fragment: bool) -> Result<T> {
    let templated = source.contains("{{");
    let rendered = template::render(source, path, false)?;
    let input = rendered.as_str();
    // frp tries TOML first, and a .toml syntax error is final. An extensionless
    // config or a TOML file with another suffix must keep working.
    let toml_hint = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
    let toml = toml::from_str::<toml::Table>(input);
    let mut normalize = |value: &mut Value| {
        if let Some(check) = audit.as_deref_mut() { check.document(value, role, fragment); }
        let result = schema::normalize(value, role, strict);
        if templated {
            // Even an unknown field name may have been constructed from an environment secret.
            result.map_err(|_| anyhow!("invalid rendered frp configuration fields in {}", path.display()))
        } else {
            result.map_err(|err| {
                let reason = err.to_string();
                let field = reason.rsplit_once("config.").map(|(_, name)| name)
                    .filter(|name| name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._[]".contains(&b)));
                let label = field.map(|name| crate::diagnostic::field(path, input, name))
                    .unwrap_or_else(|| path.display().to_string());
                err.context(format!("checking frp fields in {label}. Check the field name and nesting for this proxy type"))
            })
        }
    };
    if toml_hint || toml.is_ok() {
        let diagnostic = |e: toml::de::Error| crate::diagnostic::toml_error(path, input, e, templated);
        let mut value = serde_json::to_value(toml.map_err(diagnostic)?).context("invalid TOML value")?;
        let changed = normalize(&mut value)?;
        if !changed {
            return toml::from_str(input).map_err(diagnostic);
        }
        return serde_json::from_value(value).map_err(|_| anyhow!("invalid TOML configuration fields in {}", path.display()));
    }
    if input.trim_start().starts_with('{') {
        let diagnostic = |e: serde_json::Error| {
            anyhow!(
                "invalid JSON configuration in {} at line {}, column {}",
                path.display(),
                e.line(),
                e.column()
            )
        };
        let mut value = rfrp_json::parse(input.as_bytes())
            .map_err(|e| anyhow!("{e} in {}", path.display()))?;
        let changed = normalize(&mut value)?;
        if !changed {
            return serde_json::from_str(input).map_err(diagnostic);
        }
        return serde_json::from_value(value).map_err(|_| anyhow!("invalid JSON configuration fields in {}", path.display()));
    }

    // Match frp's strict YAML path: expand YAML merge keys, discard top-level
    // dot-prefixed anchor definitions, then validate the concrete role schema.
    // Parser diagnostics can include passwords or the source line.
    let mut mapping = yaml::mapping(input, role == Role::Server && !strict)
        .map_err(|_| anyhow!("invalid YAML mapping in {}", path.display()))?;
    mapping.retain(|key, _| !key.starts_with('.'));
    let mut value = Value::Object(mapping);
    normalize(&mut value)?;
    serde_json::from_value(value)
        .map_err(|_| anyhow!("invalid YAML configuration fields in {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::trim_file_token;

    #[test]
    fn file_token_trims_only_edge_whitespace() {
        assert!(trim_file_token(b"").is_empty());
        assert!(trim_file_token("\r\n\u{2003}\t".as_bytes()).is_empty());
        assert_eq!(trim_file_token(b"  a b\r\n"), b"a b");
        assert_eq!(trim_file_token(b" \xff \xfe "), b"\xff \xfe");
        assert_eq!(trim_file_token(b"\xff "), b"\xff");
        assert_eq!(trim_file_token(b" \xff"), b"\xff");
    }
}

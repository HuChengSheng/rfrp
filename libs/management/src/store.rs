//! Dynamic Store and effective route definitions on the frpc management listener.
//! Returned documents can include plugin credentials and visitor secrets.
use crate::{Client, Error, Result};
use hyper::{header::HeaderValue, Method};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, sync::Arc};

/// A saved definition may contain credentials. Do not log or serialize this snapshot.
pub struct StoreSnapshot {
    pub definition: Value,
    kind: StoreKind,
    name: String,
    version: Option<HeaderValue>,
    endpoint: Arc<()>,
}

impl StoreSnapshot {
    pub fn versioned(&self) -> bool { self.version.is_some() }

    fn version_for(&self, client: &Client) -> Result<&HeaderValue> {
        if !Arc::ptr_eq(&client.endpoint, &self.endpoint) { return Err(Error::InvalidArgument); }
        self.version.as_ref().ok_or(Error::Unversioned)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreKind {
    Proxy,
    Visitor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouteSource {
    File,
    Store,
    None,
}

/// Local selection and application, independent of subsequent gateway admission.
#[derive(Serialize, Deserialize)]
pub struct StoreExplanation {
    pub kind: StoreKind,
    pub name: String,
    pub file_enabled: Option<bool>,
    pub store_enabled: Option<bool>,
    pub selected_by_start: bool,
    pub selected_source: RouteSource,
    pub applied_source: RouteSource,
    pub matches_applied: Option<bool>,
    pub after_delete_source: RouteSource,
    pub store_apply_failed: bool,
    pub draining: bool,
    pub desired_revision: u64,
    pub applied_revision: u64,
}

impl StoreKind {
    fn collection(self) -> &'static str {
        match self {
            Self::Proxy => "proxies",
            Self::Visitor => "visitors",
        }
    }

    fn types(self) -> &'static [&'static str] {
        match self {
            Self::Proxy => &["tcp", "udp", "http", "https", "tcpmux", "stcp", "sudp", "xtcp"],
            Self::Visitor => &["stcp", "sudp", "xtcp"],
        }
    }

    fn path(self, name: Option<&str>) -> Result<String> {
        let mut path = format!("/api/store/{}", self.collection());
        if let Some(name) = name {
            path.push('/');
            path.push_str(&segment(name)?);
        }
        Ok(path)
    }

    // Require exactly one matching type block. A returned definition must
    // also identify itself inside the block, as in frpc v0.72.0.
    fn identity(self, doc: &Value, response: bool) -> Option<(&str, &str)> {
        let name = doc.get("name")?.as_str()?;
        let ty = doc.get("type")?.as_str()?;
        if name.trim().is_empty() || !self.types().contains(&ty)
            || self.types().iter().filter(|&&k| !doc[k].is_null()).count() != 1 {
            return None;
        }
        let block = doc.get(ty)?.as_object()?;
        for (field, expected) in [("name", name), ("type", ty)] {
            match block.get(field) {
                None if !response => {}
                Some(v) if v.as_str() == Some(expected) => {}
                _ => return None,
            }
        }
        Some((name, ty))
    }

    fn decode(self, bytes: &[u8], name: &str, ty: Option<&str>) -> Result<Value> {
        let doc = rfrp_json::parse(bytes).map_err(|_| Error::InvalidResponse)?;
        let (actual_name, actual_type) = self.identity(&doc, true).ok_or(Error::InvalidResponse)?;
        if actual_name != name || ty.is_some_and(|t| t != actual_type) {
            return Err(Error::InvalidResponse);
        }
        Ok(doc)
    }
}

fn segment(name: &str) -> Result<String> {
    if name.trim().is_empty() || matches!(name, "." | "..") || name.contains('/') || name.chars().any(char::is_control) {
        return Err(Error::InvalidArgument);
    }
    Ok(utf8_percent_encode(name, NON_ALPHANUMERIC).to_string())
}

impl Client {
    /// rfrpc extension. Reports only source flags and revisions, never raw configuration.
    pub async fn explain_store(&self, kind: StoreKind, name: &str) -> Result<StoreExplanation> {
        let uri = format!("{}/explain", kind.path(Some(name))?);
        let reply = self.get(&uri).await?;
        let view: StoreExplanation = serde_json::from_slice(&reply.data).map_err(|_| Error::InvalidResponse)?;
        if view.kind != kind || view.name != name || view.applied_revision > view.desired_revision
            || (view.applied_revision == 0) != view.matches_applied.is_none() {
            return Err(Error::InvalidResponse);
        }
        Ok(view)
    }

    /// Stored definitions, including disabled entries. Do not log the returned objects.
    pub async fn list_store(&self, kind: StoreKind) -> Result<Vec<Value>> {
        let reply = self.get(&kind.path(None)?).await?;
        let mut doc = rfrp_json::parse(&reply.data).map_err(|_| Error::InvalidResponse)?;
        let Some(Value::Array(entries)) = doc.get_mut(kind.collection()).map(Value::take) else {
            return Err(Error::InvalidResponse);
        };
        let mut seen = HashSet::new();
        for entry in &entries {
            let (name, _) = kind.identity(entry, true).ok_or(Error::InvalidResponse)?;
            if !seen.insert(name) { return Err(Error::InvalidResponse); }
        }
        Ok(entries)
    }

    pub async fn get_store(&self, kind: StoreKind, name: &str) -> Result<Value> {
        let reply = self.get(&kind.path(Some(name))?).await?;
        kind.decode(&reply.data, name, None)
    }

    /// Fetch one entry and its strong version, if supported by the peer.
    pub async fn get_store_snapshot(&self, kind: StoreKind, name: &str) -> Result<StoreSnapshot> {
        let reply = self.get(&kind.path(Some(name))?).await?;
        let definition = kind.decode(&reply.data, name, None)?;
        let version = reply.etag.filter(|tag| {
            let bytes = tag.as_bytes();
            bytes.strip_prefix(b"\"rfrp-store-").and_then(|s| s.strip_suffix(b"\""))
                .is_some_and(|suffix| suffix.len() == 32 && suffix.iter().all(u8::is_ascii_hexdigit))
        });
        Ok(StoreSnapshot { definition, kind, name: name.to_owned(), version, endpoint: self.endpoint.clone() })
    }

    /// Read the active definition, falling back to Store when no active entry exists.
    pub async fn route_config(&self, kind: StoreKind, name: &str) -> Result<Value> {
        let resource = match kind { StoreKind::Proxy => "proxy", StoreKind::Visitor => "visitor" };
        let reply = self.get(&format!("/api/{resource}/{}/config", segment(name)?)).await?;
        kind.decode(&reply.data, name, None)
    }

    /// Create a Store entry from a v0.72.0 definition envelope. Never retries.
    pub async fn create_store(&self, kind: StoreKind, doc: &Value) -> Result<Value> {
        self.write_store(kind, None, doc, None).await
    }

    /// Replace one existing definition, with an explicit target name.
    pub async fn update_store(&self, kind: StoreKind, name: &str, doc: &Value) -> Result<Value> {
        self.write_store(kind, Some(name), doc, None).await
    }

    /// rfrpc extension. Never retry unconditionally or use the stock mutation
    /// route if a different client takes over the management port.
    pub async fn update_store_if_current(&self, snapshot: &StoreSnapshot, doc: &Value) -> Result<Value> {
        let version = snapshot.version_for(self)?;
        self.write_store(snapshot.kind, Some(&snapshot.name), doc, Some(version)).await
    }

    async fn write_store(&self, kind: StoreKind, target: Option<&str>, doc: &Value,
                         version: Option<&HeaderValue>) -> Result<Value> {
        let (name, ty) = kind.identity(doc, false).ok_or(Error::InvalidArgument)?;
        segment(name)?;
        if target.is_some_and(|n| n != name) { return Err(Error::InvalidArgument); }
        let body = serde_json::to_string(doc).map_err(|_| Error::InvalidArgument)?;
        if body.len() > 1024 * 1024 { return Err(Error::TooLarge); }
        let method = if target.is_some() { Method::PUT } else { Method::POST };
        let mut path = kind.path(target)?;
        if version.is_some() { path.push_str("/conditional"); }
        let reply = self.request(method, &path, &body, version).await?;
        kind.decode(&reply.data, name, Some(ty))
    }

    /// Removes only the stored entry. A same-name static route may become active.
    pub async fn delete_store(&self, kind: StoreKind, name: &str) -> Result<()> {
        self.request(Method::DELETE, &kind.path(Some(name))?, "", None).await?;
        Ok(())
    }

    /// rfrpc extension. Rejects an outdated or unversioned snapshot.
    pub async fn delete_store_if_current(&self, snapshot: &StoreSnapshot) -> Result<()> {
        let version = snapshot.version_for(self)?;
        let path = format!("{}/conditional", snapshot.kind.path(Some(&snapshot.name))?);
        self.request(Method::DELETE, &path, "", Some(version)).await?;
        Ok(())
    }
}

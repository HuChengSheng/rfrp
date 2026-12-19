//! Persist raw definitions and build independent, completed routing snapshots.
mod definition;
pub(crate) use definition::definition;
use crate::config::{PreparedRoutes, Proxy, Routes, Visitor};
use anyhow::{ensure, Context, Result};
use frp_wire::session::Format;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::{BTreeMap, HashSet}, fs, io::{self, Read, Write}, path::{Path, PathBuf}, sync::Arc};
use crate::persistence;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings { path: PathBuf }

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind { Proxy, Visitor }

impl Kind {
    pub fn collection(self) -> &'static str {
        match self { Self::Proxy => "proxies", Self::Visitor => "visitors" }
    }
    fn types(self) -> &'static [&'static str] {
        match self {
            Self::Proxy => &["tcp","udp","http","https","tcpmux","stcp","sudp","xtcp"],
            Self::Visitor => &["stcp","sudp","xtcp"],
        }
    }
    fn flatten(self, payload: Value, path_name: Option<&str>) -> Result<Value> {
        let name = payload["name"].as_str().context("missing name")?;
        let typ = payload["type"].as_str().context("missing type")?;
        ensure!(!name.trim().is_empty() && path_name.is_none_or(|path| path == name), "invalid name");
        ensure!(self.types().contains(&typ), "invalid type");
        ensure!(self.types().iter().filter(|&&k| !payload[k].is_null()).count() == 1, "expected one type block");
        let mut block = payload[typ].clone();
        ensure!(block.is_object(), "invalid type block");
        block["name"] = name.into();
        block["type"] = typ.into();
        rfrp_config::compat::normalize_store_entry(&mut block, self == Self::Visitor)?;
        Ok(block)
    }
}

// Preserve the serialized definition when compatibility decoding changes a
// field (null, spelling, etc.). Editing a different route must not silently
// migrate this one, or confuse a concurrent disk edit with an unchanged file.
#[derive(Clone)]
struct StoredRoute {
    config: Arc<Value>,
    original: Option<Arc<Value>>,
    version: std::sync::OnceLock<u128>,
}

// Disk conflict checks compare definitions, not in-memory representation tags.
impl PartialEq for StoredRoute {
    fn eq(&self, other: &Self) -> bool { self.persisted() == other.persisted() }
}

impl StoredRoute {
    fn from_disk(kind: Kind, original: Value) -> Result<Self> {
        let mut config = original.clone();
        rfrp_config::compat::normalize_store_entry(&mut config, kind == Kind::Visitor)?;
        let original = (original != config).then(|| Arc::new(original));
        Ok(Self { config: Arc::new(config), original, version: Default::default() })
    }

    fn persisted(&self) -> &Value {
        self.original.as_deref().unwrap_or(&self.config)
    }

    fn enabled(&self) -> bool { enabled(&self.config) }

    // A fresh version on every successful replacement, even a delete/create
    // of identical data. Never derive a publicly visible tag from a secret.
    fn tag(&self) -> String {
        format!("\"rfrp-store-{:032x}\"", self.version.get_or_init(rand::random))
    }
}

type Definitions = BTreeMap<String, StoredRoute>;
#[derive(Clone)]
pub(crate) struct RouteDefinition {
    pub(crate) raw: Arc<Value>,
    pub(crate) from_store: bool,
}
pub(crate) type RouteDefinitions = BTreeMap<(Kind, String), RouteDefinition>;

struct FileEntry {
    path: PathBuf,
    index: usize,
    definition: Arc<Value>,
}

impl FileEntry {
    fn merge(&self, kind: Kind, into: &mut PreparedRoutes, user: &str, previous: Option<&Routes>) -> Result<()> {
        let block = self.definition.as_ref();
        let location = || format!("{}[{}] in {}", kind.collection(), self.index, self.path.display());
        let invalid = |_| anyhow::anyhow!("invalid fields at {}", location());
        match kind {
            Kind::Proxy => into.merge([Proxy::deserialize(block).map_err(invalid)?],
                                      &self.path, user, previous),
            Kind::Visitor => into.merge_visitors([Visitor::deserialize(block).map_err(invalid)?], &self.path),
        }.with_context(location)
    }
}

#[derive(Default, Clone, PartialEq)]
struct Data {
    proxies: Definitions,
    visitors: Definitions,
    extensions: Arc<serde_json::Map<String, Value>>,
    // An empty Store and an absent Store are different generations on disk.
    exists: bool,
}

impl Data {
    fn entries(&self, kind: Kind) -> &Definitions {
        match kind { Kind::Proxy => &self.proxies, Kind::Visitor => &self.visitors }
    }
    fn entries_mut(&mut self, kind: Kind) -> &mut Definitions {
        match kind { Kind::Proxy => &mut self.proxies, Kind::Visitor => &mut self.visitors }
    }
    fn read(path: &Path, audit: Option<&mut rfrp_config::compat::UpstreamCheck>) -> Result<Self> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        persistence::no_follow(&mut opts);
        let mut file = match opts.open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        persistence::regular(&file.metadata()?).context("expected regular Store file")?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let doc = rfrp_json::parse(&bytes).context("invalid store JSON")?;
        if let Some(check) = audit { check.store(&doc); }
        let (proxies, visitors, extensions) = rfrp_config::compat::store_collections(doc)?;
        let mut data = Self { exists: true, extensions: Arc::new(extensions), ..Self::default() };
        for (kind, records) in [(Kind::Proxy, proxies), (Kind::Visitor, visitors)] {
            for block in records {
                let route = StoredRoute::from_disk(kind, block)?;
                let name = route.config["name"].as_str().filter(|s| !s.is_empty()).context("missing store entry name")?;
                // Proxy and visitor names are separate namespaces. Do not let
                // a later disk record silently replace an earlier definition.
                let slot = data.entries_mut(kind).entry(name.to_owned());
                match slot {
                    std::collections::btree_map::Entry::Vacant(entry) => { entry.insert(route); }
                    std::collections::btree_map::Entry::Occupied(_) => {
                        anyhow::bail!("duplicate Store name in {}", kind.collection());
                    }
                }
            }
        }
        Ok(data)
    }
    fn write(&self, path: &Path, previous: &Data) -> Result<bool, StatusCode> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let io_error = |error: io::Error| {
            eprintln!("Store persistence failed ({:?}, OS code {:?})", error.kind(), error.raw_os_error());
            StatusCode::INTERNAL_SERVER_ERROR
        };
        fs::create_dir_all(parent).map_err(io_error)?;
        #[cfg(unix)]
        let directory = fs::File::open(parent).map_err(io_error)?;
        let mut lock_name = path.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock = persistence::lock_file(Path::new(&lock_name)).map_err(io_error)?;
        lock.try_lock().map_err(|e| match e {
            fs::TryLockError::WouldBlock => StatusCode::CONFLICT,
            fs::TryLockError::Error(_) => StatusCode::INTERNAL_SERVER_ERROR,
        })?;
        let mut disk = Value::Object(self.extensions.as_ref().clone());
        for kind in [Kind::Proxy, Kind::Visitor] {
            let entries = self.entries(kind);
            if !entries.is_empty() {
                disk[kind.collection()] = Value::Array(entries.values().map(|row| row.persisted().clone()).collect());
            }
        }
        let mut staged = persistence::stage(parent).map_err(io_error)?;
        serde_json::to_writer_pretty(staged.as_file_mut(), &disk).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        staged.write_all(b"\n").map_err(io_error)?;
        // Recheck under the sibling lock after serialization. External editors
        // may have removed or created the file while this client was running.
        if &Self::read(path, None).map_err(|error| {
            if let Some(cause) = error.downcast_ref::<io::Error>() {
                eprintln!("Store read failed ({:?}, OS code {:?})", cause.kind(), cause.raw_os_error());
            }
            StatusCode::INTERNAL_SERVER_ERROR
        })? != previous {
            return Err(StatusCode::CONFLICT);
        }
        if previous.exists {
            let mut opts = fs::OpenOptions::new();
            opts.write(true);
            persistence::no_follow(&mut opts);
            let file = opts.open(path).map_err(io_error)?;
            let meta = file.metadata().map_err(io_error)?;
            persistence::regular(&meta).map_err(io_error)?;
            if meta.permissions().readonly() {
                eprintln!("Store target is read-only");
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
        persistence::publish(staged, path, previous.exists).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists { StatusCode::CONFLICT }
            else {
                eprintln!("Store publication failed ({:?}, OS code {:?})", error.kind(), error.raw_os_error());
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;
        #[cfg(unix)]
        return Ok(directory.sync_all().is_ok());
        #[cfg(not(unix))]
        Ok(true)
    }
}

pub struct Sources {
    pub(crate) plugin_dns: crate::dns::Resolver,
    pub(crate) details_enabled: bool,
    pub(crate) virtual_net: Option<ipnet::IpNet>,
    pub path: Option<PathBuf>,
    data: Data,
    // A committed change can fail dependency validation before publication.
    // A subsequent successful Store mutation or file reload publishes the full set.
    apply_failed: bool,
    proxies: BTreeMap<String, FileEntry>,
    visitors: BTreeMap<String, FileEntry>,
    user: String,
    start: HashSet<String>,
    format: Format,
}

impl Sources {
    pub fn open(settings: &Settings, file: &Path, current: Option<&Self>, user: &str, start: &HashSet<String>,
                format: Format, audit: Option<&mut rfrp_config::compat::UpstreamCheck>) -> Result<Self> {
        let path = (!settings.path.as_os_str().is_empty()).then(|| file.parent().unwrap_or(Path::new(".")).join(&settings.path));
        let data = if let Some(previous) = current {
            ensure!(previous.path == path, "changing store.path requires restart");
            previous.data.clone()
        } else if let Some(path) = &path {
            Data::read(path, audit).with_context(|| format!("reading Store {}. Check store.path, JSON syntax, file read access and directory permissions", path.display()))?
        } else { Data::default() };
        Ok(Self { path, data, plugin_dns: Default::default(), apply_failed: false, proxies: BTreeMap::new(), visitors: BTreeMap::new(),
                  user: user.into(), start: start.clone(), format, virtual_net: None, details_enabled: false })
    }
    pub fn add_file(&mut self, path: &Path, proxies: Vec<Value>, visitors: Vec<Value>) -> Result<()> {
        if let Some(store) = &self.path {
            if let Ok(existing) = fs::canonicalize(store) {
                ensure!(existing != fs::canonicalize(path)?, "Store path overlaps a client configuration file");
            }
        }
        // Modern files have already passed typed-envelope and leaf checks.
        // Reserve names even for disabled and unselected entries. Never print
        // a name supplied by a template when reporting a duplicate.
        for (kind, map, entries) in [
            (Kind::Proxy, &mut self.proxies, proxies),
            (Kind::Visitor, &mut self.visitors, visitors),
        ] {
            let collection = kind.collection();
            for (index, block) in entries.into_iter().enumerate() {
                let name = block["name"].as_str().filter(|n| !n.is_empty())
                    .with_context(|| format!("missing {collection}[{index}].name in {}", path.display()))?;
                if let Some(prev) = map.get(name) {
                    anyhow::bail!("duplicate {collection}[{index}].name in {} (first at {collection}[{}].name in {})",
                                  path.display(), prev.index, prev.path.display());
                }
                map.insert(name.to_owned(), FileEntry { path: path.into(), index, definition: Arc::new(block) });
            }
        }
        Ok(())
    }

    pub(crate) fn stored_definition(&self, kind: Kind, name: &str) -> Option<&Value> {
        self.data.entries(kind).get(name).map(|row| row.config.as_ref())
    }

    pub(crate) fn explain(&self, kind: Kind, name: &str, status: &crate::status::Status,
                          desired: &Routes) -> Option<Value> {
        let file = match kind {
            Kind::Proxy => self.proxies.get(name).map(|e| e.definition.as_ref()),
            Kind::Visitor => self.visitors.get(name).map(|e| e.definition.as_ref()),
        };
        let saved = self.stored_definition(kind, name);
        let (applied_revision, active) = status.applied_definition(kind, name);
        if file.is_none() && saved.is_none() && active.is_none() { return None; }
        let selected = self.selected(name);
        let file_enabled = file.map(enabled);
        let store_enabled = saved.map(enabled);
        let fallback = if selected && file_enabled == Some(true) { file } else { None };
        let candidate = saved.filter(|v| selected && enabled(v)).or(fallback);
        let source = if selected && store_enabled == Some(true) { "store" }
            else if fallback.is_some() { "file" } else { "none" };
        let applied = match &active {
            Some(entry) if entry.from_store => "store",
            Some(_) => "file",
            None => "none",
        };
        let matches = (applied_revision != 0).then(|| {
            source == applied && candidate == active.as_ref().map(|entry| entry.raw.as_ref())
        });
        Some(json!({
            "name": name, "kind": match kind { Kind::Proxy => "proxy", Kind::Visitor => "visitor" },
            "file_enabled": file_enabled, "store_enabled": store_enabled, "selected_by_start": selected,
            "selected_source": source, "applied_source": applied, "matches_applied": matches,
            "after_delete_source": if fallback.is_some() { "file" } else { "none" },
            "store_apply_failed": self.apply_failed, "draining": desired.draining,
            "desired_revision": desired.revision, "applied_revision": applied_revision,
        }))
    }

    fn selected(&self, name: &str) -> bool {
        self.start.is_empty() || self.start.contains(name)
    }

    // Only effective HTTP definitions may determine a group's shared
    // admission policy. Validate the overlay before publishing a file
    // reload or writing a Store candidate, including a DELETE fallback.
    fn validate_http_groups(&self, data: &Data) -> Result<()> {
        use frp_wire::http_policy::Policy;
        let stored = data.entries(Kind::Proxy);
        let files = self.proxies.iter().filter(|(name, _)|
            !stored.get(*name).is_some_and(StoredRoute::enabled))
            .map(|(name, entry)| (name, entry.definition.as_ref()));
        let overrides = stored.iter().map(|(name, entry)| (name, entry.config.as_ref()));
        let mut groups = BTreeMap::new();
        for (name, entry) in files.chain(overrides) {
            if !self.selected(name) || !enabled(entry) || entry["type"] != "http"
                || entry["loadBalancer"]["group"].as_str().is_none_or(str::is_empty)
            {
                continue;
            }
            let proxy = Proxy::deserialize(entry).map_err(|_| anyhow::anyhow!("invalid HTTP group fields"))?;
            let registration = crate::session::registration(name, &proxy);
            let policy = Policy::parse(&registration, "http")?;
            let lb = proxy.load_balancer;
            let mut domains = proxy.custom_domains.into_iter().filter(|s| !s.is_empty());
            let domain = domains.next();
            ensure!(domains.next().is_none() && domain.is_some() == proxy.subdomain.is_empty()
                    && proxy.locations.len() <= 1, "HTTP group requires one domain and one location");
            let route = (domain, proxy.subdomain, proxy.locations.into_iter().next().unwrap_or_default(), lb.group_key);
            match groups.entry(lb.group) {
                std::collections::btree_map::Entry::Vacant(slot) => { slot.insert((route, policy)); }
                std::collections::btree_map::Entry::Occupied(slot) => {
                    let (first, shared) = slot.get();
                    ensure!(first == &route && shared.same_group_policy(&policy),
                            "HTTP group members must share the same route, group key, authentication and header rules");
                }
            }
        }
        Ok(())
    }

    // Official verify and file reload check the enabled file entries before
    // the Store overlay. Startup selects the merged routes instead. Never let
    // a broken fallback block a Store repair through the mutation API.
    pub(crate) fn check_shadowed_files(&self, previous: Option<&Routes>) -> Result<()> {
        for (kind, entries) in [(Kind::Proxy, &self.proxies), (Kind::Visitor, &self.visitors)] {
            for (name, entry) in entries {
                if self.selected(name) && enabled(&entry.definition)
                    && self.data.entries(kind).get(name).is_some_and(StoredRoute::enabled) {
                    entry.merge(kind, &mut PreparedRoutes::default(), &self.user, previous)?;
                }
            }
        }
        Ok(())
    }

    pub fn prepare(&self, previous: Option<&Routes>) -> Result<PreparedRoutes> {
        self.validate_http_groups(&self.data)?;
        self.prepare_validated(previous)
    }

    // The caller has already checked the effective HTTP groups. Store
    // writes perform this check on the candidate before it reaches disk.
    fn prepare_validated(&self, previous: Option<&Routes>) -> Result<PreparedRoutes> {
        let mut result = PreparedRoutes { plugin_dns: self.plugin_dns.clone(), ..Default::default() };
        for (kind, files) in [(Kind::Proxy, &self.proxies), (Kind::Visitor, &self.visitors)] {
            let stored = self.data.entries(kind);
            for (name, entry) in files {
                if !self.selected(name) || !enabled(&entry.definition) || stored.get(name).is_some_and(StoredRoute::enabled) {
                    continue;
                }
                entry.merge(kind, &mut result, &self.user, previous)?;
                if self.details_enabled {
                    result.definitions.insert((kind,name.clone()), RouteDefinition { raw:entry.definition.clone(), from_store:false });
                }
            }
            for (name, entry) in stored {
                if !self.selected(name) || !entry.enabled() { continue; }
                let block = entry.config.as_ref();
                let file = self.path.as_deref().context("missing Store path")?;
                if self.details_enabled {
                    result.definitions.insert((kind,name.clone()), RouteDefinition {
                        raw: entry.config.clone(), from_store: true,
                    });
                }
                match kind {
                    Kind::Proxy => {
                        let mut p = Proxy::deserialize(block).map_err(|_| anyhow::anyhow!("invalid stored proxy fields"))?;
                        p.from_store = true;
                        result.merge([p], file, &self.user, previous)?;
                    }
                    Kind::Visitor => {
                        let v = Visitor::deserialize(block).map_err(|_| anyhow::anyhow!("invalid stored visitor fields"))?;
                        result.merge_visitors([v], file)?;
                    }
                }
            }
        }
        crate::config::visitor_order(&result.visitors)?;
        for (name,p) in &result.proxies { crate::session::check_proxy_frame(self.format,name,p)?; }
        result.validate_virtual_net(self.virtual_net)?;
        Ok(result)
    }

    pub(crate) fn tag(&self, kind: Kind, name: &str) -> Option<String> {
        self.data.entries(kind).get(name).map(StoredRoute::tag)
    }

    pub fn request(&mut self, method: &Method, kind: Kind, name: Option<&str>, body: Option<Value>,
                   updates: &tokio::sync::watch::Sender<Arc<Routes>>) -> Result<Option<Value>,StoreError> {
        let path = self.path.as_deref().ok_or(StatusCode::NOT_FOUND)?;
        let old = self.data.entries(kind);
        if method == Method::GET {
            return Ok(Some(match name {
                Some(n) => definition(&old.get(n).ok_or(StatusCode::NOT_FOUND)?.config, kind, false),
                None => json!({(kind.collection()):old.values().map(|row| definition(&row.config, kind, false)).collect::<Vec<_>>()}),
            }));
        }
        let mut candidate = self.data.clone();
        let entries = candidate.entries_mut(kind);
        let response = match (method,name) {
            (&Method::POST,None) | (&Method::PUT,Some(_)) => {
                let block = kind.flatten(body.ok_or(StatusCode::BAD_REQUEST)?,name).map_err(|_| StatusCode::BAD_REQUEST)?;
                let n = block["name"].as_str().ok_or(StatusCode::BAD_REQUEST)?;
                let mut check = PreparedRoutes::default();
                let validation = match kind {
                    Kind::Proxy => serde_json::from_value(block.clone()).map_err(anyhow::Error::from)
                        .and_then(|p| check.merge([p],path,&self.user,None)),
                    Kind::Visitor => serde_json::from_value(block.clone()).map_err(anyhow::Error::from)
                        .and_then(|v| check.merge_visitors([v],path)),
                };
                validation.and_then(|_| check.validate_virtual_net(self.virtual_net)).map_err(|_| StatusCode::BAD_REQUEST)?;
                if method == Method::POST && old.contains_key(n) { return Err(StatusCode::CONFLICT.into()); }
                if method == Method::PUT && !old.contains_key(n) { return Err(StatusCode::NOT_FOUND.into()); }
                let response = definition(&block, kind, false);
                entries.insert(n.to_owned(), StoredRoute {
                    config: Arc::new(block), original: None, version: Default::default(),
                });
                Some(response)
            }
            (&Method::DELETE,Some(n)) => {
                entries.remove(n).ok_or(StatusCode::NOT_FOUND)?;
                None
            }
            _ => return Err(StatusCode::METHOD_NOT_ALLOWED.into()),
        };
        if kind == Kind::Proxy {
            self.validate_http_groups(&candidate).map_err(|_| StoreError {
                code: StatusCode::BAD_REQUEST, message: "inconsistent HTTP group policy",
            })?;
        }
        let synced = candidate.write(path,&self.data).map_err(|code| StoreError {
            code, message: if code == StatusCode::CONFLICT { "Store is busy or its file changed" } else { "failed to persist Store update. Check store.path, available space and write permissions on its directory and file. In Docker mount the directory read-write" },
        })?;
        candidate.exists = true;
        self.data = candidate;
        self.apply_failed = true;
        // v0.72 retains committed Store objects when runtime dependencies fail.
        let previous = updates.borrow().clone();
        let prepared = self.prepare_validated(Some(&previous)).map_err(|_| StoreError {
            code: StatusCode::INTERNAL_SERVER_ERROR, message: "Store update persisted; runtime configuration was rejected",
        })?;
        let revision = updates.borrow().revision + 1;
        updates.send_replace(Arc::new(Routes { revision, draining: false, visitors: prepared.visitors,
            dns_revision: previous.dns_revision,
            stun: previous.stun.clone(),
            plugin_dns: self.plugin_dns.clone(),
            definitions: Arc::new(prepared.definitions),
            proxies: prepared.proxies.into_iter().map(|(name,p)| (name,Arc::new(p))).collect() }));
        self.apply_failed = false;
        if !synced {
            return Err(StoreError { code: StatusCode::INTERNAL_SERVER_ERROR, message: "Store update applied; directory sync failed" });
        }
        Ok(response)
    }
}

fn enabled(raw: &Value) -> bool { raw["enabled"] != false }

pub struct StoreError {
    pub code: StatusCode,
    pub message: &'static str,
}

impl From<StatusCode> for StoreError {
    fn from(code: StatusCode) -> Self {
        Self { code, message: code.canonical_reason().unwrap_or("Store request failed") }
    }
}

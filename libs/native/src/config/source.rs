//! Decode each file with its own schema, then validate a single candidate.
//! Fragments can add list entries. Scalar and transport settings stay in the root.
use super::{ClientConfig, Field, Grant, Hint, ServerConfig, Service, ServiceKind};
use crate::session::MAX_SERVICES;
use anyhow::{ensure, Context, Result};
use rfrp_config::{
    diagnostic,
    discovery::{self, MAX_CONFIG_BYTES as MAX_BYTES},
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::HashSet,
    ops::Range,
    path::{Component, Path, PathBuf},
};
use zeroize::Zeroizing;

const MAX_FILES: usize = 64;

fn read(path: &Path, remaining: usize) -> Result<Zeroizing<String>> {
    let mut text = Zeroizing::new(String::new());
    discovery::read_into(path, remaining, &mut text)?;
    Ok(text)
}

pub(super) struct Fragment {
    path: PathBuf,
    text: Zeroizing<String>,
    entries: Vec<(&'static str, Range<usize>)>,
}

impl Fragment {
    fn append<T>(&mut self, key: &'static str, dest: &mut Vec<T>, mut extra: Vec<T>) {
        if !extra.is_empty() {
            self.entries
                .push((key, dest.len()..dest.len() + extra.len()));
            dest.append(&mut extra);
        }
    }
}

// Local verification may show paths. IPC and embedded reloads get only schema
// coordinates from this same snapshot, never file names or parser errors.
#[derive(Debug)]
struct Location {
    path: PathBuf,
    fragment: Option<usize>,
    field: String,
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "check configuration in {}{}", self.path.display(), self.field)
    }
}

fn locate(
    path: &Path,
    text: &str,
    sources: &[Fragment],
    origins: &[usize],
    file_counts: Option<(usize, usize)>,
    field: Option<&Field>,
) -> Location {
    let main = |field| Location { path: path.to_owned(), fragment: None, field };
    let Some(Field(name)) = field else { return main(String::new()) };
    let indexed = name.split_once('[').and_then(|(key, rest)| {
        let (index, suffix) = rest.split_once(']')?;
        Some((key, index.parse::<usize>().ok()?, suffix))
    });
    let Some((key, index, suffix)) = indexed else {
        return main(diagnostic::field_location(path, text, name));
    };
    // Store entries follow the expanded file entries, so resolve ownership
    // before mapping a generated service back to its unexpanded source row.
    if let Some((services, access)) = file_counts {
        let offset = match key {
            "services" => index.checked_sub(services),
            "access" => index.checked_sub(access),
            _ => None,
        };
        if let Some(offset) = offset {
            return main(format!("{} (Store {key}[{offset}]{suffix})",
                diagnostic::field_location(path, text, "store_file")));
        }
    }
    let row = match key {
        "services" => origins.get(index).copied().unwrap_or(index),
        _ => index,
    };
    for (i, source) in sources.iter().enumerate() {
        if let Some((_, range)) = source.entries.iter().find(|(k, r)| *k == key && r.contains(&row)) {
            let local = format!("{key}[{}]{suffix}", row - range.start);
            return Location {
                path: source.path.clone(),
                fragment: Some(i),
                field: diagnostic::field_location(&source.path, &source.text, &local),
            };
        }
    }
    main(diagnostic::field_location(path, text, &format!("{key}[{row}]{suffix}")))
}

pub(super) fn reload_location(error: &anyhow::Error) -> Option<String> {
    let location = error.downcast_ref::<Location>();
    let source = match location.and_then(|loc| loc.fragment) {
        Some(i) => format!("includes[{i}]"),
        None => "main configuration".to_owned(),
    };
    if let Some(loc) = location.filter(|loc| !loc.field.is_empty()) {
        return Some(format!("{source}{}", loc.field));
    }
    if let Some(at) = diagnostic::parse_location(error) {
        return Some(format!("{source}{at}"));
    }
    if let Some(Field(name)) = error.downcast_ref::<Field>() {
        return Some(format!("{source} [{name}]"));
    }
    location.map(|_| source)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientPart {
    #[serde(default)]
    services: Vec<Service>,
    #[serde(default)]
    access: Vec<crate::private::Access>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerPart {
    #[serde(default)]
    routes: Vec<crate::ingress::Rule>,
    #[serde(default)]
    private_services: Vec<crate::private::Rule>,
    #[serde(default)]
    port_limits: Vec<crate::bandwidth::PortLimit>,
    #[serde(default)]
    grants: Vec<Grant>,
}

pub(super) trait Root: DeserializeOwned {
    fn warnings(&self) -> &[(String, String)] { &[] }
    fn includes(&mut self) -> Vec<PathBuf>;
    fn append(&mut self, file: &mut Fragment) -> Result<()>;
    fn expand(&mut self) -> Result<Vec<usize>> {
        Ok(Vec::new())
    }
    fn counts_before_store(&self) -> Option<(usize, usize)> {
        None
    }
}

impl Root for ClientConfig {
    fn counts_before_store(&self) -> Option<(usize, usize)> {
        self.store_file.as_ref().map(|_| (self.services.len(), self.access.len()))
    }
    fn includes(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.includes)
    }
    fn append(&mut self, file: &mut Fragment) -> Result<()> {
        let part: ClientPart = discovery::decode(&file.path, &file.text)?;
        file.append("services", &mut self.services, part.services);
        file.append("access", &mut self.access, part.access);
        Ok(())
    }

    fn expand(&mut self) -> Result<Vec<usize>> {
        if self.services.iter().all(|s| s.count.is_none()) {
            return Ok(Vec::new());
        }
        let mut origins = Vec::new();
        for (index, mut row) in std::mem::take(&mut self.services).into_iter().enumerate() {
            let count = row.count.take();
            let size = usize::from(count.unwrap_or(1));
            let field = |key: &str| Field(format!("services[{index}].{key}"));
            if size == 0 || self.services.len() + size > MAX_SERVICES {
                return Err(anyhow::Error::new(Hint("use a positive count and at most 64 mappings per client after expansion"))
                    .context(field(if count.is_some() { "count" } else { "name" })));
            }
            if let Some(count) = count {
                expand_ports(&mut self.services, row, count).with_context(|| field("count"))?;
            } else {
                self.services.push(row);
            }
            origins.extend(std::iter::repeat_n(index, size));
        }
        Ok(origins)
    }
}

fn expand_ports(out: &mut Vec<Service>, row: Service, count: u16) -> Result<()> {
    ensure!(
        matches!(row.kind, ServiceKind::Tcp | ServiceKind::Udp)
            && row.plugin.is_none()
            && row.files.is_none()
            && row.forward.is_none()
            && row.http.is_none()
            && row.cert_file.is_none()
            && row.key_file.is_none()
            && row.ca_file.is_none()
            && !row.target.contains('/')
            && row.target.len() <= 512,
        Hint("count requires a plain TCP or UDP host:port target")
    );
    let first = row
        .port
        .filter(|&p| p != 0)
        .context(Hint("count requires a fixed nonzero gateway port"))?;
    super::host(&row.target).context(Hint("count requires a host:port target"))?;
    let (host, port) = row.target.rsplit_once(':').context("expected host:port")?;
    let local = port.parse::<u16>()?;
    let last = first
        .checked_add(count - 1)
        .context(Hint("gateway port range exceeds 65535"))?;
    local
        .checked_add(count - 1)
        .context(Hint("target port range exceeds 65535"))?;
    ensure!(
        super::valid_name(&row.name) && row.name.len() + 1 + last.to_string().len() <= 128,
        Hint("use a nonempty name that fits 128 bytes including the generated -PORT suffix")
    );
    for port in first..=last {
        let mut service = row.clone();
        service.name = format!("{}-{port}", row.name);
        service.port = Some(port);
        service.target = format!("{host}:{}", local + (port - first));
        out.push(service);
    }
    Ok(())
}

impl Root for ServerConfig {
    fn warnings(&self) -> &[(String, String)] {
        self.auth.as_ref().map_or(&[], crate::token::Auth::warnings)
    }
    fn includes(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.includes)
    }
    fn append(&mut self, file: &mut Fragment) -> Result<()> {
        let part: ServerPart = discovery::decode(&file.path, &file.text)?;
        file.append("routes", &mut self.routes, part.routes);
        file.append(
            "private_services",
            &mut self.private_services,
            part.private_services,
        );
        file.append("port_limits", &mut self.port_limits, part.port_limits);
        file.append("grants", &mut self.grants, part.grants);
        Ok(())
    }
}

fn resolve(base: &Path, name: &Path, seen: &mut HashSet<PathBuf>) -> Result<PathBuf> {
    ensure!(name.components().all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        && matches!(name.extension().and_then(|e| e.to_str()), Some("toml" | "json" | "yaml" | "yml")),
        "use a relative .toml, .json, .yaml or .yml filename under the main configuration directory");
    let joined = base.join(name);
    let path = joined
        .canonicalize()
        .map_err(|e| discovery::read_error(&joined, e))?;
    ensure!(
        path.starts_with(base),
        "fragment resolves outside the main configuration directory"
    );
    ensure!(
        seen.insert(path.clone()),
        "duplicate fragment or reference to the main configuration"
    );
    Ok(path)
}

pub(super) fn parse<C: Root>(
    path: &Path,
    text: &str,
    validate: impl FnOnce(&mut C) -> Result<()>,
) -> Result<C> {
    process(path, text, |mut cfg| {
        validate(&mut cfg)?;
        for (field, message) in cfg.warnings() {
            eprintln!("Warning: {}. {message}", diagnostic::field(path, text, field));
        }
        Ok(cfg)
    })
}

fn process<C: Root, T>(
    path: &Path,
    text: &str,
    finish: impl FnOnce(C) -> Result<T>,
) -> Result<T> {
    let mut candidate: C = discovery::decode(path, text)?;
    let files = candidate.includes();
    if files.len() > MAX_FILES {
        return Err(anyhow::Error::new(Hint("at most 64 fragments. Combine files or remove unused includes"))
            .context(Location { path: path.to_owned(), fragment: None,
                field: diagnostic::field_location(path, text, "includes") }));
    }
    let mut sources = Vec::with_capacity(files.len());
    if !files.is_empty() {
        let parent = path
            .parent()
            .filter(|s| !s.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let base = parent.canonicalize()?;
        let mut seen = HashSet::new();
        if path.try_exists()? {
            seen.insert(path.canonicalize()?);
        }
        let mut remaining = MAX_BYTES - text.len();
        for (i, name) in files.iter().enumerate() {
            let location = || Location {
                path: path.to_owned(),
                fragment: None,
                field: diagnostic::field_location(path, text, &format!("includes[{i}]")),
            };
            let path = resolve(&base, name, &mut seen)
                .context(Hint("check the fragment path, permissions and duplicate includes")).with_context(location)?;
            let text = read(&path, remaining)
                .context(Hint("check fragment read access, UTF-8 encoding and the combined 4 MiB limit")).with_context(location)?;
            remaining -= text.len();
            let mut file = Fragment {
                path,
                text,
                entries: Vec::new(),
            };
            candidate.append(&mut file).with_context(|| Location {
                path: file.path.clone(),
                fragment: Some(i),
                field: String::new(),
            })?;
            if file.entries.is_empty() {
                return Err(anyhow::Error::new(Hint("expected at least one mapping, access listener, route, grant or port limit"))
                    .context(Location { path: file.path, fragment: Some(i), field: String::new() }));
            }
            sources.push(file);
        }
    }
    // Expansion errors already use the source row. Later validation errors use
    // the expanded index, which must be mapped back before locating a fragment.
    let origins = candidate.expand().map_err(|err| {
        let location = locate(path, text, &sources, &[], None, err.downcast_ref());
        err.context(location)
    })?;
    let counts = candidate.counts_before_store();
    finish(candidate).map_err(|err| {
        let location = locate(path, text, &sources, &origins, counts, err.downcast_ref());
        err.context(location)
    })
}

pub(super) fn load<C: Root>(path: &Path, validate: impl FnOnce(&mut C) -> Result<()>) -> Result<C> {
    parse(path, &read(path, MAX_BYTES)?, validate)
}

pub(super) fn reload<T>(path: &Path, canonical: &Path, finish: impl FnOnce(ClientConfig) -> Result<T>) -> Result<T> {
    // Pin the root as before. Reload checks credentials and dynamic permissions
    // against the active session, without repeating startup side effects.
    process(path, &read(canonical, MAX_BYTES)?, finish)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_ranges_preserve_ipv6_and_stable_names() {
        let services = |count: u16| {
            let input = format!("server='localhost:7443'\n[[services]]\nname='lan'\nport=65534\ncount={count}\ntarget='[::1]:65534'");
            parse::<ClientConfig>(Path::new("client.toml"), &input, |_| Ok(())).map(|c| c.services)
        };
        let all = services(2).unwrap();
        assert_eq!(all[0].name, services(1).unwrap()[0].name);
        assert_eq!(all[1].name, "lan-65535");
        assert_eq!(all[1].target, "[::1]:65535");
        assert!(services(3).is_err());
    }

    #[test]
    fn a_literal_is_never_expanded_and_the_wire_cannot_request_environment_access() {
        let text = r#"name = "${HOME}"
target = "localhost:80"
port = 6000"#;
        assert_eq!(toml::from_str::<Service>(text).unwrap().name, "${HOME}");
        let value = serde_json::json!({"type":"ptcp","provider":{"env":"PATH"},"service":"test"});
        assert!(serde_json::from_value::<crate::private::Target>(value).is_err());
    }

    #[test]
    fn validation_points_to_the_local_index_in_the_second_fragment() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("client.toml");
        let root = "server='localhost:7443'\nincludes=['a.toml','b.toml']\n";
        let service = "[[services]]\nname='first'\nport=6001\ntarget='localhost:80'\n";
        std::fs::write(tmp.path().join("a.toml"), service).unwrap();
        std::fs::write(
            tmp.path().join("b.toml"),
            service.replace("first", "second"),
        )
        .unwrap();
        let result = parse(&path, root, |cfg: &mut ClientConfig| {
            assert_eq!(cfg.services[0].name, "first");
            assert_eq!(cfg.services[1].name, "second");
            Err(anyhow::anyhow!("duplicate port").context(Field("services[1].port".into())))
        });
        let error = result.err().unwrap().to_string();
        assert!(
            error.contains("b.toml at line 3") && error.contains("[services[0].port]"),
            "{error}"
        );
    }
}

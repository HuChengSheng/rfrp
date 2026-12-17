//! Decode the legacy [common] format before applying the normal role schema.
mod fields;
mod values;

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use values::Resolver;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role { Client, Server }

type Section = BTreeMap<String, String>;
type Sections = BTreeMap<String, Section>;

fn header(line: &str) -> Option<&str> {
    let (name, suffix) = line.strip_prefix('[')?.rsplit_once(']')?;
    let tail = suffix.trim_start();
    (!name.is_empty() && (tail.is_empty() || tail.starts_with(['#', ';']))).then_some(name)
}

pub(super) fn detected(input: &str) -> bool {
    let input = input.trim_start_matches('\u{feff}');
    if !input.lines().any(|line| header(line.trim()) == Some("common")) {
        return false;
    }
    if input.contains("{{") {
        // frp probes the unrendered document with ini.Load. A header in a
        // conditional modern template need not select the legacy function set.
        let mut raw = Sections::new();
        return parse(input, &mut raw).is_ok() && raw.contains_key("common");
    }
    // An apparent section inside a valid TOML multiline string is just data.
    !toml::from_str::<toml::Table>(input).is_ok_and(|table| !table.contains_key("common"))
}

fn parse<'a>(input: &'a str, sections: &mut Sections) -> Result<Vec<&'a str>> {
    let mut plugin_sections = Vec::new();
    let mut section = sections.entry("DEFAULT".to_owned()).or_default();
    let mut lines = input.trim_start_matches('\u{feff}').split_inclusive('\n').enumerate();
    while let Some((idx, physical)) = lines.next() {
        let line = physical.trim();
        let number = idx + 1;
        if line.is_empty() || line.starts_with(['#', ';']) { continue; }
        if line.starts_with('[') {
            let name = header(line).with_context(|| format!("invalid INI section on line {number}"))?;
            if name.starts_with("plugin.") && !sections.contains_key(name) {
                plugin_sections.push(name);
            }
            section = sections.entry(name.to_owned()).or_default();
            continue;
        }
        let (key, value) = physical.split_once(['=', ':']).with_context(|| format!("expected INI assignment on line {number}"))?;
        let key = key.trim();
        ensure!(!key.is_empty(), "empty INI key on line {number}");
        section.insert(key.to_owned(), values::read(value, &mut lines)
            .with_context(|| format!("invalid INI value on line {number}"))?);
    }
    Ok(plugin_sections)
}

pub(super) fn convert(input: &str, role: Role, audit: Option<&mut super::UpstreamCheck>) -> Result<Value> {
    parse_config(input, role, audit, None)
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub patterns: Vec<String>,
    pub includes: usize,
    pub inactive: usize,
    pub unmapped: usize,
    pub variables: usize,
    pub locations: Vec<String>,
    // Range port expressions are resolved before the generated sections
    // replace local_port and remote_port with concrete port numbers.
    range_variables: BTreeMap<String, HashSet<String>>,
    default_variables: HashSet<String>,
}

impl Snapshot {
    fn inspect_defaults(&mut self, sections: &Sections, resolver: &Resolver<'_, '_>) {
        let used = std::mem::take(&mut self.default_variables);
        self.inspect("DEFAULT".into(), &sections["DEFAULT"], |_| false,
                     |k| used.contains(k) || resolver.referenced("DEFAULT", k));
    }

    // Never echo key names: an INI template may render a secret into
    // either the name or the value. Report positions in the new JSON.
    fn inspect(&mut self, location: String, section: &Section, supported: impl Fn(&str) -> bool,
               referenced: impl Fn(&str) -> bool) {
        let mut count = 0;
        for key in section.keys().filter(|key| !supported(key)) {
            if referenced(key) { self.variables += 1; } else { count += 1; }
        }
        self.unmapped += count;
        if count > 0 && self.locations.len() < 32 {
            self.locations.push(format!("{location} ({count})"));
        }
    }
}

pub(super) fn parse_config(input: &str, role: Role, mut audit: Option<&mut super::UpstreamCheck>,
                           mut snapshot: Option<&mut Snapshot>) -> Result<Value> {
    let mut sections = Sections::new();
    let plugin_sections = parse(input, &mut sections)?;
    ensure!(sections.contains_key("common"), "missing [common]");
    let mut budget = 64 * 1024 * 1024;
    if snapshot.is_some() {
        let fields = &sections["common"];
        let other = if role == Role::Client { Role::Server } else { Role::Client };
        ensure!(!fields.keys().any(|k| fields::common_key(other,k) && !fields::common_key(role,k)),
                "common settings for the other role");
        ensure!(role != Role::Server || sections.keys().all(|k| matches!(k.as_str(), "DEFAULT" | "common")
                || k.starts_with("plugin.")), "unexpected gateway section");
    }
    let mut resolver = Resolver::new(&sections, &mut budget).tracking(snapshot.is_some());
    let common = resolver.section("common", |k| fields::common_key(role, k))?;
    if let Some(info) = &mut snapshot {
        info.inspect("common".into(), &sections["common"], |k| fields::common_key(role, k) && k != "log_way",
                     |k| resolver.referenced("common", k));
    }
    let mut out = fields::common(&common, role)?;
    if role == Role::Server {
        let mut plugins = Vec::new();
        let mut names = HashSet::new();
        let supported = |k: &str| matches!(k, "addr" | "path" | "ops" | "tlsVerify");
        for &section in &plugin_sections {
            let name = section["plugin.".len()..].trim();
            ensure!(names.insert(name), "duplicate legacy server plugin name");
            let options = resolver.section(section, supported)?;
            plugins.push(fields::server_plugin(name, &options)?);
        }
        if let Some(info) = &mut snapshot {
            for (index,section) in plugin_sections.into_iter().enumerate() {
                info.inspect(format!("httpPlugins[{index}]"), &sections[section], supported,
                             |k| resolver.referenced(section, k));
            }
            info.inspect_defaults(&sections, &resolver);
        }
        out["httpPlugins"] = Value::Array(plugins);
        if let Some(check) = audit { check.document(&out, role, false); }
        return Ok(out);
    }
    if let Some(info) = &mut snapshot {
        info.default_variables.extend(resolver.default_keys().map(str::to_owned));
    }
    drop(resolver);
    let mut combined = String::new();
    for pattern in values::list(common.get("includes").map_or("", String::as_str)) {
        if let Some(info) = &mut snapshot { info.patterns.push(pattern.clone()); }
        for path in super::include_files(&pattern)? {
            if let Some(info) = &mut snapshot { info.includes += 1; }
            if combined.is_empty() {
                combined.push_str(input);
                combined.push('\n');
            }
            combined.push_str(&super::template::read(&path, true)?);
            combined.push('\n');
        }
    }
    if !combined.is_empty() {
        let original = snapshot.as_ref().map(|_| (sections["common"].clone(), sections["DEFAULT"].clone()));
        sections.clear();
        parse(&combined, &mut sections).context("reading combined legacy INI includes")?;
        if let (Some((before, defaults)), Some(info)) = (original, &mut snapshot) {
            // Only the root's common section is used for login and policy.
            let merged = &sections["common"];
            info.inspect("includes.common".into(), merged, |k| before.get(k) == merged.get(k), |_| false);
            // A later DEFAULT can replace an alias used only by the root.
            // Do not mark its new value as consumed by the earlier read.
            info.default_variables.retain(|key| defaults.get(key) == sections["DEFAULT"].get(key));
        }
    }
    let start = values::list(common.get("start").map_or("", String::as_str));
    let selected: HashSet<_> = start.iter().map(String::as_str).collect();
    // Preflight also reviews routes excluded by start. Only the regular
    // selection enters the client configuration and loads plugin resources.
    if audit.is_some() || snapshot.is_some() {
        expand_ranges(&mut sections, &HashSet::new(), &mut budget, snapshot.as_deref_mut())?;
    } else {
        expand_ranges(&mut sections, &selected, &mut budget, None)?;
    }
    let mut inactive = [0usize; 2];
    let mut proxies = Vec::new();
    let mut visitors = Vec::new();
    let mut review = Vec::new();
    let mut resolver = Resolver::new(&sections, &mut budget).tracking(snapshot.is_some());
    for name in sections.keys() {
        if name == "common" || name == "DEFAULT" || name.starts_with("range:") { continue; }
        let enabled = selected.is_empty() || selected.contains(name.as_str());
        if !enabled && audit.is_none() && snapshot.is_none() { continue; }
        let (visitor, entries) = match resolver.role(name)?.as_str() {
            "" | "server" => (false, &mut proxies),
            "visitor" => (true, &mut visitors),
            _ => bail!("legacy role must be server or visitor"),
        };
        let section = resolver.section(name, |k| fields::route_key(visitor, k))?;
        if snapshot.is_some() { review.push((name,visitor,entries.len())); }
        let mut value = fields::route(&section, visitor)?;
        value["name"] = name.as_str().into();
        if !visitor && value["type"].as_str().unwrap_or("").is_empty() { value["type"] = json!("tcp"); }
        if let Some(check) = audit.as_deref_mut() {
            let index = if enabled {
                entries.len()
            } else {
                let count = &mut inactive[usize::from(visitor)];
                *count += 1;
                *count - 1
            };
            check.legacy_route(&value, visitor, enabled, index);
        }
        if !enabled {
            if let Some(info) = &mut snapshot { info.inactive += 1; } else { continue; }
        }
        entries.push(value);
    }
    // A child encountered later may be the only consumer of a parent key.
    if let Some(info) = &mut snapshot {
        for (name, visitor, index) in review {
            let group = if visitor { "visitors" } else { "proxies" };
            let variables = info.range_variables.remove(name);
            info.inspect(format!("{group}[{index}]"), &sections[name],
                         |k| k == "role" || fields::route_key(visitor, k),
                         |k| resolver.referenced(name, k) || variables.as_ref().is_some_and(|keys| keys.contains(k)));
        }
        info.inspect_defaults(&sections, &resolver);
    }
    // Audit common options once, before adding the routes reviewed above.
    if let Some(check) = audit { check.document(&out, role, false); }
    if snapshot.is_some() && !start.is_empty() { out["start"] = json!(start); }
    out["proxies"] = Value::Array(proxies);
    out["visitors"] = Value::Array(visitors);
    Ok(out)
}

fn expand_ranges(sections: &mut Sections, selected: &HashSet<&str>, budget: &mut usize,
                 mut snapshot: Option<&mut Snapshot>) -> Result<()> {
    let mut expansion_bytes = 0usize;
    let ranges: Vec<_> = sections.keys().filter(|k| k.starts_with("range:")).cloned().collect();
    // A selected section can inherit fields from an unselected generated parent.
    let mut needed = selected.clone();
    for &name in selected {
        let mut child = name;
        while let Some((parent, _)) = child.rsplit_once('.') {
            needed.insert(parent);
            child = parent;
        }
    }
    for name in ranges {
        let base = name["range:".len()..].trim();
        let mut resolver = Resolver::new(sections, budget).tracking(snapshot.is_some());
        let local = ports(&resolver.value(&name, "local_port")?)?;
        let remote = ports(&resolver.value(&name, "remote_port")?)?;
        ensure!(local.len() == remote.len(), "legacy range has different local and remote port counts");
        let section = sections[&name].clone();
        let used: HashSet<_> = section.keys().filter(|key| resolver.referenced(&name, key)).cloned().collect();
        if let Some(info) = &mut snapshot {
            info.default_variables.extend(resolver.default_keys().map(str::to_owned));
        }
        let section_size = section.iter().map(|(k, v)| k.len() + v.len() + 64).sum::<usize>() + base.len() + 256;
        for (index, (local, remote)) in local.iter().zip(remote).enumerate() {
            let name = format!("{base}_{index}");
            if !needed.is_empty() && !needed.contains(name.as_str()) { continue; }
            expansion_bytes = expansion_bytes.saturating_add(section_size);
            ensure!(expansion_bytes <= 64 * 1024 * 1024, "legacy range expansion exceeds 64 MiB");
            if let Some(info) = &mut snapshot {
                if !used.is_empty() { info.range_variables.insert(name.clone(), used.clone()); }
            }
            let entry = sections.entry(name).or_default();
            entry.extend(section.clone());
            entry.insert("local_port".into(), local.to_string());
            entry.insert("remote_port".into(), remote.to_string());
        }
    }
    Ok(())
}

fn span(s: &str) -> Result<(u16, u16)> {
    let (start, end) = s.split_once('-').unwrap_or((s, s));
    let start = start.trim().parse::<u16>().context("invalid INI port")?;
    let end = end.trim().parse::<u16>().context("invalid INI port")?;
    ensure!(start <= end, "reversed INI port range");
    Ok((start, end))
}

fn ports(input: &str) -> Result<Vec<u16>> {
    let mut ports = Vec::new();
    for item in input.split(',') {
        let (start, end) = span(item)?;
        ensure!(ports.len() + usize::from(end - start) < 65536, "legacy port list exceeds 65536 entries");
        ports.extend(start..=end);
    }
    Ok(ports)
}

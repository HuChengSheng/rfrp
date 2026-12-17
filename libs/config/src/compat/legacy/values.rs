use super::{Section, Sections};
use anyhow::{bail, ensure, Context, Result};

pub(super) fn read<'a>(
    raw: &'a str,
    lines: &mut impl Iterator<Item = (usize, &'a str)>,
) -> Result<String> {
    let value = raw.trim_start();
    let quote = if value.starts_with("\"\"\"") && value.len() > 3 {
        Some("\"\"\"")
    } else if value.starts_with('\u{60}') {
        Some("\u{60}")
    } else {
        None
    };
    if let Some(quote) = quote {
        let first = &value[quote.len()..];
        if let Some((body, _)) = first.rsplit_once(quote) {
            return Ok(body.to_owned());
        }
        let mut result = first.to_owned();
        for (_, next) in lines {
            if let Some((body, tail)) = next.rsplit_once(quote) {
                if !tail.trim_end().ends_with('\\') {
                    result.push_str(body);
                    return Ok(result);
                }
            }
            result.push_str(next);
        }
        bail!("unterminated multiline INI string");
    }
    let value = value.trim_end();
    if let Some(first) = value.strip_suffix('\\') {
        let mut result = first.to_owned();
        for (_, next) in lines {
            let next = next.trim();
            if let Some(part) = next.strip_suffix('\\') {
                result.push_str(part);
            } else {
                result.push_str(next);
                break;
            }
        }
        return Ok(result);
    }
    let value = match value.chars().next() {
        Some(q @ ('"' | '\'')) => value.strip_prefix(q).and_then(|s| s.strip_suffix(q))
            .filter(|inner| !inner.contains(q)).unwrap_or(value),
        _ => value,
    };
    Ok(value.to_owned())
}

// Match the first go-ini %\(([^)]+)\)s reference.
fn reference(mut text: &str) -> Option<(&str, &str)> {
    loop {
        let start = &text[text.find("%(")?..];
        let (key, tail) = start[2..].split_once(')')?;
        if !key.is_empty() && tail.starts_with('s') {
            return Some((&start[..key.len() + 4], key));
        }
        text = tail;
    }
}

// go-ini splits slice options after evaluating the whole value.
pub(super) fn list(raw: &str) -> Vec<String> {
    let mut fields = Vec::new();
    if raw.is_empty() { return fields; }
    let mut chars = raw.chars();
    let mut field = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            ',' => {
                fields.push(field.trim().to_owned());
                field.clear();
            }
            '\\' => match chars.next() {
                Some(ch @ ('\\' | ',')) => field.push(ch),
                Some(ch) => { field.push('\\'); field.push(ch); }
                None => break,
            },
            _ => field.push(ch),
        }
    }
    fields.push(field.trim().to_owned());
    fields
}

#[derive(Clone, Copy)]
struct Key<'a> {
    owner: &'a str,
    name: &'a str,
    raw: &'a str,
}

pub(super) struct Resolver<'a, 'b> {
    sections: &'a Sections,
    budget: &'b mut usize,
    // Track only substitutions actually performed by the legacy reader.
    // A raw metadata/header value containing %(key)s does not use that key.
    used: Option<std::collections::HashSet<(&'a str, &'a str)>>,
}

impl<'a, 'b> Resolver<'a, 'b> {
    pub(super) fn new(sections: &'a Sections, budget: &'b mut usize) -> Self {
        Self { sections, budget, used: None }
    }

    pub(super) fn tracking(mut self, enabled: bool) -> Self {
        if enabled { self.used = Some(Default::default()); }
        self
    }

    pub(super) fn referenced(&self, section: &str, key: &str) -> bool {
        self.used.as_ref().is_some_and(|used| used.contains(&(section,key)))
    }

    pub(super) fn default_keys(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.used.iter().flatten().filter_map(|&(section,key)| (section == "DEFAULT").then_some(key))
    }

    fn lookup(&self, mut section: &str, name: &str) -> Option<Key<'a>> {
        loop {
            if let Some((owner, fields)) = self.sections.get_key_value(section) {
                if let Some((name, raw)) = fields.get_key_value(name) {
                    return Some(Key { owner, name, raw });
                }
            }
            section = section.rsplit_once('.')?.0;
        }
    }

    fn expand(&mut self, key: Key<'a>, stack: &mut Vec<(&'a str, &'a str)>) -> Result<String> {
        if reference(key.raw).is_none() { return Ok(key.raw.to_owned()); }
        let id = (key.owner, key.name);
        ensure!(!stack.contains(&id), "cyclic legacy INI interpolation");
        ensure!(stack.len() < 99, "legacy INI interpolation nesting exceeds 99");
        stack.push(id);
        let mut value = key.raw.to_owned();
        for _ in 0..99 {
            let Some((pattern, name)) = reference(&value) else { break };
            let target = self.lookup(key.owner, name).filter(|k| (k.owner, k.name) != id)
                .or_else(|| self.lookup("DEFAULT", name));
            // The first missing key stops substitution, including any later references.
            let Some(target) = target else { break };
            if let Some(used) = &mut self.used {
                used.insert((target.owner, target.name));
            }
            let replacement = self.expand(target, stack)?;
            let count = value.matches(pattern).count();
            let bytes = (value.len() - count * pattern.len())
                .checked_add(count.checked_mul(replacement.len()).context("INI expansion too large")?)
                .context("INI expansion too large")?;
            ensure!(bytes <= 1024 * 1024, "expanded INI value exceeds 1 MiB");
            *self.budget = self.budget.checked_sub(bytes.max(1)).context("INI expansion exceeds 64 MiB")?;
            value = value.replace(pattern, &replacement);
        }
        stack.pop();
        Ok(value)
    }

    pub(super) fn value(&mut self, section: &str, name: &str) -> Result<String> {
        let key = self.lookup(section, name).context("missing legacy INI field")?;
        self.expand(key, &mut Vec::new())
    }

    pub(super) fn role(&mut self, name: &str) -> Result<String> {
        match self.lookup(name, "role") {
            Some(key) => self.expand(key, &mut Vec::new()),
            None => Ok(String::new()),
        }
    }

    pub(super) fn section(&mut self, name: &'a str, wanted: impl Fn(&str) -> bool) -> Result<Section> {
        let mut result = Section::new();
        let mut owner = Some(name);
        while let Some(parent) = owner {
            if let Some(fields) = self.sections.get(parent) {
                for (field, raw) in fields {
                    if !wanted(field) || result.contains_key(field) { continue; }
                    // Legacy frp takes these map entries from KeysHash (raw and local).
                    let map_field = ["meta_", "header_", "plugin_", "oidc_additional_"].iter()
                        .any(|prefix| field.starts_with(prefix));
                    if map_field && parent != name { continue; }
                    let value = if map_field { raw.clone() } else { self.value(parent, field)? };
                    result.insert(field.clone(), value);
                }
            }
            owner = parent.rsplit_once('.').map(|(ancestor, _)| ancestor);
        }
        Ok(result)
    }
}

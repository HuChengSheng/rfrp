//! frp v0.72.0 uses go-yaml v2 followed by a JSON round trip. Resolve
//! ambiguous scalars before Serde loses their spelling and quoting style.
use anyhow::{ensure, Context, Result};
use serde_json::{Map, Value};
use serde_saphyr::granit_parser::{Event, Parser};
use std::borrow::Cow;

// sigs.k8s.io/yaml v1.6.0 uses strconv.FormatFloat(x, 'g', -1, 32)
// for numeric keys and for coercions to strings. Ryū supplies the shortest
// round-trip digits. Go chooses scientific notation outside [1e-4, 1e6).
fn float_string(value: f64) -> Result<String> {
    let n = value as f32;
    ensure!(n.is_finite(), "YAML float exceeds finite single precision");
    if n == 0.0 {
        return Ok(if n.is_sign_negative() { "-0" } else { "0" }.into());
    }
    let mut buffer = ryu::Buffer::new();
    let raw = buffer.format_finite(n.abs());
    let (mantissa, exp) = match raw.split_once('e') {
        Some((m, e)) => (m, e.parse::<i32>()?),
        None => (raw, 0),
    };
    let digits = mantissa.replace('.', "");
    let significant = digits.trim_start_matches('0');
    let decimal = mantissa.find('.').unwrap_or(mantissa.len()) as i32 + exp
        - (digits.len() - significant.len()) as i32;
    let digits = significant.trim_end_matches('0');
    let sign = if n.is_sign_negative() { "-" } else { "" };
    let exponent = decimal - 1;
    if !(-4..6).contains(&exponent) {
        let (leading, rest) = digits.split_at(1);
        let point = if rest.is_empty() { "" } else { "." };
        Ok(format!("{sign}{leading}{point}{rest}e{exponent:+03}"))
    } else if decimal <= 0 {
        Ok(format!("{sign}0.{}{digits}", "0".repeat((-decimal) as usize)))
    } else if decimal as usize >= digits.len() {
        Ok(format!("{sign}{digits}{}", "0".repeat(decimal as usize - digits.len())))
    } else {
        let (a, b) = digits.split_at(decimal as usize);
        Ok(format!("{sign}{a}.{b}"))
    }
}

fn boolean(s: &str) -> Option<bool> {
    match s {
        "y" | "Y" | "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => Some(true),
        "n" | "N" | "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => Some(false),
        _ => None,
    }
}

// strconv.ParseInt with base zero comes first. A plain 08080 fails octal
// parsing but Go then accepts it as decimal float, rendered as 8080 in JSON.
fn number(text: &str, tag: Option<&str>, key: bool) -> Result<Option<String>> {
    let raw = text.strip_prefix(['-', '+']).unwrap_or(text);
    if !raw.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return Ok(None);
    }
    if tag.is_none() && !raw.starts_with('0') && !raw.contains(['_', '.', 'e', 'E']) {
        return Ok(None);
    }
    let plain = text.replace('_', "");
    let value = if let Ok(n) = super::go_integer(&plain) {
        if tag != Some("float") { return Ok(Some(n.to_string())); }
        n as f64
    } else {
        ensure!(tag != Some("int"), "invalid tagged YAML integer");
        if !plain.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E')) {
            return Ok(None);
        }
        let Ok(value) = plain.parse::<f64>() else { return Ok(None) };
        ensure!(value.is_finite(), "invalid YAML float");
        value
    };
    // Preserve the distinction between 1000000 and 1000000.0 until the
    // target field is known. It matters for both strings and aliases.
    Ok(Some(if key { float_string(value)? } else { ryu::Buffer::new().format_finite(value).to_owned() }))
}

fn replacement(text: &str, tag: Option<&str>, key: bool) -> Result<Option<String>> {
    // serde_json cannot represent these numbers and could otherwise turn
    // them into null, silently clearing a configured credential.
    ensure!(!matches!(text.trim_start_matches(['+', '-']),
        ".nan" | ".NaN" | ".NAN" | ".inf" | ".Inf" | ".INF"), "nonfinite YAML scalar");
    if let Some(kind) = tag {
        match kind {
            "int" | "float" => {
                let n = number(text, tag, key)?.context("invalid tagged YAML number")?;
                return Ok(Some(if key { format!("\"{n}\"") } else { n }));
            }
            "bool" => ensure!(boolean(text).is_some(), "invalid tagged YAML boolean"),
            _ => return Ok(None),
        }
    }
    if let Some(b) = boolean(text) {
        // Kubernetes converts YAML bool and integer map keys to strings.
        return Ok(Some(if key { format!("\"{b}\"") } else { b.to_string() }));
    }
    if ["true", "false", "yes", "no", "on", "off"].iter().any(|s| text.eq_ignore_ascii_case(s)) {
        return Ok(Some(format!("\"{text}\"")));
    }
    let Some(n) = number(text, None, key)? else { return Ok(None) };
    Ok(Some(if key { format!("\"{n}\"") } else { n }))
}

fn canonical(input: &str) -> Result<Cow<'_, str>> {
    // Work on parser-provided byte spans only. Do not split on ':' or '#'
    // or re-interpret a quoted value, comment, folded block, or alias.
    let mut result = String::new();
    let mut cursor = 0;
    let mut parents: Vec<Option<bool>> = Vec::new();
    for item in Parser::new_from_str(input) {
        let (event, span) = item.map_err(|_| anyhow::anyhow!("invalid YAML"))?;
        if event.is_node() {
            let mut key = false;
            if let Some(Some(next_key)) = parents.last_mut() {
                key = *next_key;
                *next_key = !key;
            }
            if let Some((text, style)) = event.scalar() {
                let tag = event.tag();
                if let Some(tag) = tag {
                    if !matches!(tag.core_suffix(), Some("int" | "bool" | "float")) { continue; }
                } else if !style.is_plain() {
                    continue;
                }
                let Some(value) = replacement(text, tag.and_then(|t| t.core_suffix()), key)? else { continue };
                let range = span.byte_range().context("missing YAML scalar location")?;
                // Leave a string tag at the original indentation. Removing
                // the tag would make its separating space part of the indent.
                if key && tag.is_some() {
                    let prefix = span.tag_span().and_then(|s| s.byte_range())
                        .context("missing YAML key tag location")?;
                    result.push_str(input.get(cursor..prefix.start).context("overlapping YAML tags")?);
                    result.push_str("!!str");
                    cursor = prefix.end;
                }
                if span.slice(input) == Some(&value) { continue; }
                result.push_str(input.get(cursor..range.start).context("overlapping YAML scalars")?);
                result.push_str(&value);
                cursor = range.end;
            }
        }
        match event {
            Event::MappingStart { .. } => parents.push(Some(true)),
            Event::SequenceStart { .. } => parents.push(None),
            Event::MappingEnd { .. } | Event::SequenceEnd { .. } => { parents.pop(); }
            _ => {}
        }
    }
    if cursor == 0 { return Ok(Cow::Borrowed(input)); }
    result.push_str(input.get(cursor..).context("invalid YAML scalar boundary")?);
    Ok(Cow::Owned(result))
}

// Explicit !!float on integral values is also reduced by Go's JSON encoder.
fn integer_floats(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(integer_floats),
        Value::Object(map) => map.values_mut().for_each(integer_floats),
        Value::Number(n) if n.is_f64() => {
            if let Some(f) = n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() <= (1u64 << 53) as f64) {
                *value = Value::from(f as i64);
            }
        }
        _ => {}
    }
}

pub(super) fn mapping(input: &str, permissive_server: bool) -> Result<Map<String, Value>> {
    let doc = canonical(input)?;
    let mut options = serde_saphyr::Options::default();
    options.legacy_octal_numbers = true;
    options.with_snippet = false;
    let mut map: Map<String, Value> = serde_saphyr::from_str_with_options(&doc, options)?;
    if permissive_server { server_strings(&mut map)?; }
    map.values_mut().for_each(integer_floats);
    Ok(map)
}

// Only the non-strict server YAML loader has a concrete Go string target.
// ClientConfig has a custom JSON decoder, even when strict_config is false.
// Convert before integral floats collapse and before assetsDir validation.
// Preserve the original keys for the schema's case-collision check.
fn server_strings(doc: &mut Map<String, Value>) -> Result<()> {
    use super::schema::matches_field;
    fn fields(block: &mut Map<String, Value>, names: &[&str]) -> Result<()> {
        for (key, value) in block {
            if !names.iter().any(|name| matches_field(key, name)) { continue; }
            if value.is_f64() {
                *value = Value::String(float_string(value.as_f64().context("invalid YAML number")?)?);
            } else if value.is_boolean() || value.is_number() {
                *value = Value::String(value.to_string());
            }
        }
        Ok(())
    }
    fields(doc, &["bindAddr", "proxyBindAddr", "subDomainHost", "custom404Page"])?;
    for (key, block) in doc {
        if matches_field(key, "httpPlugins") {
            if let Some(plugins) = block.as_array_mut() {
                for item in plugins.iter_mut().filter_map(Value::as_object_mut) {
                    fields(item, &["name", "addr", "path"])?;
                }
            }
            continue;
        }
        let Some(block) = block.as_object_mut() else { continue };
        if matches_field(key, "log") {
            fields(block, &["level", "to"])?;
        } else if matches_field(key, "auth") {
            fields(block, &["method", "token"])?;
            for (field, value) in block {
                if matches_field(field, "oidc") {
                    if let Some(oidc) = value.as_object_mut() { fields(oidc, &["issuer", "audience"])?; }
                }
            }
        } else if matches_field(key, "webServer") {
            fields(block, &["addr", "user", "password", "assetsDir"])?;
        } else if matches_field(key, "metricsServer") {
            fields(block, &["addr", "user", "password"])?;
        } else if matches_field(key, "sshTunnelGateway") {
            fields(block, &["privateKeyFile", "autoGenPrivateKeyPath", "authorizedKeysFile"])?;
        }
    }
    Ok(())
}

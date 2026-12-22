//! Report locations, never parser snippets or values. Reparse only after a failure.
use std::{fmt, path::Path};
use toml_edit::{ImDocument, Item};

mod structured;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Position(usize, usize);

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, " at line {}, column {}", self.0, self.1)
    }
}

// Store only our own diagnostic, never an error containing parser snippets.
#[derive(Debug)]
struct ParseError {
    message: String,
    at: Option<Position>,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

pub(crate) fn parse_error(
    path: &Path,
    kind: &str,
    at: Option<Position>,
    hint: impl fmt::Display,
) -> anyhow::Error {
    let suffix = at.map(|p| p.to_string()).unwrap_or_default();
    let message = format!("{kind} in {}{suffix}{hint}", path.display());
    anyhow::Error::new(ParseError { message, at })
}

/// Safe for management responses even when the diagnostic contains a local path.
pub fn parse_location(error: &anyhow::Error) -> Option<String> {
    Some(error.downcast_ref::<ParseError>()?.at?.to_string())
}

pub(crate) fn json_position(input: &str, line: usize, column: usize) -> Option<Position> {
    let text = input.split('\n').nth(line.checked_sub(1)?)?;
    // serde_json counts UTF-8 bytes. Use the same character columns as TOML.
    let byte = column.saturating_sub(1).min(text.len());
    Some(Position(line, text[..text.floor_char_boundary(byte)].chars().count() + 1))
}

pub(crate) fn yaml_position(error: &serde_saphyr::Error) -> Option<Position> {
    let p = error.location()?;
    (p.line() != 0 && p.column() != 0).then_some(Position(p.line() as usize, p.column() as usize))
}

fn position(input: &str, index: usize) -> Position {
    let prefix = &input[..input.floor_char_boundary(index.min(input.len()))];
    let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
    let col = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    Position(line, col)
}

fn locate<'a>(mut item: &'a Item, name: &str) -> Option<&'a Item> {
    if let Some(rest) = name.strip_prefix("auth.users.") {
        let users = item.get("auth")?.get("users")?;
        if let Some((id, field)) = rest.rsplit_once('.') {
            if let Some(value) = users.get(id).and_then(|account| account.get(field)) {
                return Some(value);
            }
        }
        return users.get(rest).or_else(|| rest.rsplit_once('.').and_then(|(id, _)| users.get(id)));
    }
    let mut remaining = name;
    for (depth, segment) in name.split('.').enumerate() {
        // A quoted key in a map can contain dots, e.g. "office.laptop".
        if depth > 0 && remaining.len() > segment.len() {
            if let Some(literal) = item.get(remaining) {
                return Some(literal);
            }
        }
        remaining = remaining.split_once('.').map_or("", |(_, tail)| tail);
        let (key, index) = segment
            .split_once('[')
            .map_or((segment, None), |(k, i)| (k, Some(i)));
        let Some(child) = item
            .get(key)
            .or_else(|| (depth == 0 && key == "dynamic_backends").then(|| item.get("dynamic_plugins")).flatten())
            .or_else(|| (key == "port").then(|| item.get("listen")).flatten())
        else {
            return (depth > 0).then_some(item);
        };
        item = child;
        if let Some(index) = index {
            let index = index.strip_suffix(']')?.parse::<usize>().ok()?;
            if !(key == "proxy" && index == 0 && item.is_table_like()) {
                item = item.get(index)?;
            }
        }
    }
    Some(item)
}

/// Field names are supplied by validators, not taken from credential values.
pub fn field(path: &Path, input: &str, name: &str) -> String {
    format!("{}{}", path.display(), field_location(path, input, name))
}

/// Return only a schema field and its coordinates, never the file path or contents.
pub fn field_location(path: &Path, input: &str, name: &str) -> String {
    let at = match path.extension().and_then(|s| s.to_str()) {
        Some("json" | "yml" | "yaml") => structured::locate(input, name),
        _ => ImDocument::parse(input).ok()
            .and_then(|doc| locate(doc.as_item(), name)?.span())
            .map(|span| position(input, span.start)),
    };
    format!("{} [{name}]", at.map(|p| p.to_string()).unwrap_or_default())
}

pub fn bind(
    path: &Path,
    name: &str,
    addr: impl std::fmt::Display,
    error: std::io::Error,
) -> anyhow::Error {
    let hint = match error.kind() {
        std::io::ErrorKind::AddrInUse => {
            "port already in use. Stop the other listener or choose another port"
        }
        std::io::ErrorKind::AddrNotAvailable => {
            "address unavailable. Use an IP assigned to this host or container"
        }
        std::io::ErrorKind::PermissionDenied => {
            "permission denied. Use an unprivileged port or grant bind access"
        }
        _ => "check the listen address and port",
    };
    let label = std::fs::read_to_string(path)
        .ok()
        .map(|s| field(path, &s, name))
        .unwrap_or_else(|| format!("{} [{name}]", path.display()));
    anyhow::Error::new(error).context(format!("{label} cannot bind {addr}. {hint}"))
}

// Never print the original parser error, which can quote passwords and tokens.
pub(crate) fn reason(message: &str) -> String {
    for (prefix, description) in [
        ("unknown field", "unknown field"),
        ("missing field", "missing required field"),
        ("duplicate field", "duplicate field"),
    ] {
        if let Some(rest) = message.strip_prefix(prefix) {
            let name = rest.split('`').nth(1).filter(|s| {
                s.len() <= 48 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            });
            let key = name.map(|key| format!(" '{key}'")).unwrap_or_default();
            let hint = if matches!(
                name,
                Some("proxies" | "serverAddr" | "bindPort" | "serverPort" | "visitors")
            ) {
                "use --mode frp -c FILE for an frp configuration"
            } else if name == Some("codec_capacity") && prefix == "unknown field" {
                "remove codec_capacity from the file. Use --codec-capacity N at startup or omit it for auto"
            } else if prefix == "duplicate field" {
                "keep one value per table"
            } else {
                "check the spelling and enclosing table. Root keys must precede the first table"
            };
            return format!("{description}{key}. {hint}");
        }
    }
    let hint = if message.starts_with("environment variable") || message.starts_with("invalid environment variable") {
        "check the environment variable name, value and field type. Set a nonempty single-line value in the service process"
    } else if message.starts_with("transport.proxy expects") {
        "use [transport.proxy] or [[transport.proxy]] with type (http, https or socks5), address, optional user, password_file and ca_file"
    } else if message.starts_with("transport.proxy requires") {
        "configure 1 to 4 proxy hops or omit transport.proxy"
    } else if message.contains("duplicate key") || message.contains("duplicate table") {
        "duplicate key or table. Keep one definition, or use [[services]] for multiple mappings"
    } else if message.contains("invalid socket address") || message.contains("invalid IP address") {
        "invalid address. Use an IP for proxy_bind and IP:port for listen, e.g. 127.0.0.1:7443"
    } else if message.contains("expected a port") || message.contains("u16") {
        "use a numeric port from 1 to 65535 or listen = \":6000\" for a service"
    } else if message.contains("expected a boolean") || message.contains("expected bool") {
        "expected true or false without quotes"
    } else if message.contains("expected a string") || message.contains("expected string") {
        "expected quoted text. Put double quotes around the value"
    } else if message.contains("unknown variant") || message.contains("invalid type") {
        "unsupported value or type. Check the allowed values and whether quotes are required"
    } else if message.contains("expected `=`") {
        "expected '=' between a key and its value"
    } else if message.contains("invalid table header") {
        "check the table header. Use [auth] for a section and [[services]] for a mapping"
    } else {
        "check the value type, quotes, brackets and field placement"
    };
    hint.into()
}

pub(crate) fn toml_error(
    path: &Path,
    input: &str,
    error: toml::de::Error,
    rendered: bool,
) -> anyhow::Error {
    let at = error.span().map(|span| position(input, span.start));
    if rendered {
        return parse_error(
            path, "invalid rendered TOML configuration", at, ". Check template output and field types",
        );
    }
    let key = error
        .span()
        .and_then(|span| {
            let start = input[..input.floor_char_boundary(span.start.min(input.len()))]
                .rfind('\n')
                .map_or(0, |i| i + 1);
            input[start..]
                .lines()
                .next()?
                .split_once('=')
                .map(|(k, _)| k.trim())
        })
        .filter(|k| {
            !k.is_empty()
                && k.len() < 48
                && k.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
        });
    let hint = match key {
        Some("source_ip" | "transport.source_ip") => "use a local IP address without a port, such as '192.168.1.10' or '::1'".into(),
        Some("protocol" | "transport.protocol") if error.message().contains("quic") =>
            "use 'tcp', 'quic', 'websocket' or 'wss' for the native tunnel. To forward UDP set type = 'udp' under [[services]]".into(),
        Some("multiplex" | "transport.multiplex") => "set multiplex to true or false under [transport]".into(),
        Some("balance") => "use 'round_robin', 'least_conn' or 'ip_hash'".into(),
        Some("proxy_protocol") => "use 'v1' or 'v2', or omit proxy_protocol to disable it".into(),
        Some("type") if error.message().contains("unknown variant") && error.message().contains("udp") =>
            "native services accept 'tcp', 'udp', 'http', 'https', 'tcpmux', 'ptcp' or 'pudp'. Use --mode frp with [[proxies]] for frp configurations".into(),
        Some("type") if error.message().contains("unknown variant") && error.message().contains("ptcp") =>
            "private service rules and access listeners use 'ptcp' or 'pudp'".into(),
        Some("compression") if error.message().contains("unknown variant") => "use 'auto', 'on' or 'off'".into(),
        Some("encryption") if error.message().contains("unknown variant") => "use 'required' or 'off'".into(),
        _ => reason(error.message()),
    };
    let label = key.map_or_else(String::new, |name| format!(" [{name}]"));
    parse_error(path, "invalid TOML configuration", at, format_args!("{label}: {hint}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::decode;

    #[test]
    fn structured_fields_follow_local_array_indices_and_aliases() {
        let path = Path::new("includes/services.yaml");
        let yaml = "services:\n  - port: 6000\n  - name: second # port: 7\n    listen: ':7000'\n";
        assert_eq!(field(path, yaml, "services[1].port"),
            "includes/services.yaml at line 4, column 13 [services[1].port]");
        let json = r#"{"services":[{"port":6000},{"name":"中文","listen":":7000"}]}"#;
        assert_eq!(field_location(Path::new("p.json"), json, "services[1].port"),
            " at line 1, column 50 [services[1].port]");
        assert_eq!(field_location(path, yaml, "client_id"), " [client_id]");
        assert_eq!(field_location(path, yaml, "services[2].port"), " [services[2].port]");
        assert_eq!(field_location(Path::new("a.json"), r#"{"name":"\ud83d\ude00","port":123}"#, "port"),
            " at line 1, column 31 [port]");
        assert_eq!(field_location(path, "listen: ':7443'\n", "port"),
            " at line 1, column 9 [port]");
    }

    #[test]
    fn structured_fields_handle_quoted_names_and_escaped_json() {
        let key = "auth.users.office.laptop.token_file";
        let json = r#"{"auth":{"users":{"office":{"token_file":"decoy"},
"office\u002elaptop":{"token_file":"do-not-print"}}}}"#;
        let yaml = "auth:\n  users:\n    office: {token_file: decoy}\n    'office.laptop':\n      token_file: do-not-print\n";
        assert_eq!(field_location(Path::new("gateway.json"), json, key),
            format!(" at line 2, column 36 [{key}]"));
        assert_eq!(field_location(Path::new("gateway.yml"), yaml, key),
            format!(" at line 5, column 19 [{key}]"));
    }

    #[test]
    fn structured_fields_cover_flow_maps_nested_lists_and_single_proxy() {
        let yaml = "routes:\n  - replicas: [{weight: 1}, {weight: 1234}]\ntransport:\n  proxy:\n    address: bad\n";
        let path = Path::new("gateway.yaml");
        assert_eq!(field_location(path, yaml, "routes[0].replicas[1].weight"),
            " at line 2, column 38 [routes[0].replicas[1].weight]");
        assert_eq!(field_location(path, yaml, "transport.proxy[0].address"),
            " at line 5, column 14 [transport.proxy[0].address]");
        assert_eq!(field_location(path, "port: 1\nlisten: ':2'\n", "port"),
            " at line 1, column 7 [port]");
        assert_eq!(field_location(path, "services:\n  - name: tcp\n  - name: next\n", "services[1].target"),
            " at line 3, column 5 [services[1].target]");
    }

    #[test]
    fn parse_coordinates_survive_context_without_paths_or_values() {
        #[derive(Debug, serde::Deserialize)]
        struct Sample {
            #[serde(rename = "services")]
            _services: Vec<Row>,
        }
        #[derive(Debug, serde::Deserialize)]
        struct Row {
            #[serde(rename = "port")]
            _port: u16,
        }
        for (ext, input, line) in [
            ("toml","[[services]]\nport = 'private-value'\n",2),
            ("json","{\"services\":[{\n\"port\":\"private-value\"}]}",2),
            ("json","{\n\"secret\":\"private-value\",\n\"secret\":0}",3),
            ("json","{\n\"secret\":\"private-value\",\n}",3),
            ("yml","services:\n  - port: private-value\n",2),
            ("yaml","services:\n  - port: '123'\n",2),
            ("yaml","services:\n  - port: 65536\n",2),
            ("yaml","services:\n  - port: private-value\n  wrong-indent: 42",3),
        ] {
            let file = format!("private-path/main.{ext}");
            let err = decode::<Sample>(Path::new(&file), input).unwrap_err().context("loading include");
            assert!(!format!("{err:#}").contains("private-value"));
            let at = parse_location(&err).unwrap_or_else(|| panic!("{err:#}"));
            assert!(at.starts_with(&format!(" at line {line}, column ")), "{err:#}");
            assert!(!at.contains("private") && !at.ends_with(" 0"));
        }
        assert!(parse_location(&anyhow::anyhow!("fake at line 1, column 1")).is_none());
    }

    #[test]
    fn yaml_scalar_types_preserve_normalized_semantics() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Data {
            #[serde(rename = "token")]
            _token: String,
        }
        for input in ["# secret\ntoken: 123456789\n", "# secret\ntoken: false\n"] {
            let err = decode::<Data>(Path::new("gateway.yaml"), input).unwrap_err();
            // A typed YAML decoder can coerce these to strings. It must
            // neither override the rejection nor guess a location from text.
            assert!(err.to_string().contains("expected quoted text"));
            assert!(!err.to_string().contains("123456789"));
        }
        let err = decode::<Data>(Path::new("gateway.yml"), "# secret\nunknown: private-value\n").unwrap_err();
        assert!(!err.to_string().contains("private-value"));
        assert!(parse_location(&err).is_some_and(|s| s.contains("line 2")), "{err:#}");
    }

    #[test]
    fn locate_array_alias_and_do_not_guess_missing_root_keys() {
        let path = Path::new("client.toml");
        let input = "# 第一项\n[[services]]\nport=1234\n[[services]]\nlisten=':1234'\n";
        assert_eq!(
            field(path, input, "services[1].port"),
            "client.toml at line 5, column 8 [services[1].port]"
        );
        assert_eq!(field(path, input, "client_id"), "client.toml [client_id]");
    }

    #[test]
    fn locate_quoted_account_without_exposing_the_value() {
        let path = Path::new("gateway.toml");
        let input = "[auth.users.office]\ntoken_file='first.key'\n[auth.users.'office.laptop']\ntoken_file='private.key'\n";
        assert_eq!(
            field(path, input, "auth.users.office.laptop.token_file"),
            "gateway.toml at line 4, column 12 [auth.users.office.laptop.token_file]"
        );
    }

    #[test]
    fn syntax_error_omits_source_and_template_expansions() {
        let input = "[auth]\ntoken = 'private-do-not-log";
        for rendered in [false, true] {
            let err = toml::from_str::<toml::Table>(input).unwrap_err();
            let text = toml_error(Path::new("test.toml"), input, err, rendered).to_string();
            assert!(text.contains("line 2") && !text.contains("private-do-not-log"));
        }
    }
}

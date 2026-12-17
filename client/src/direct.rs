//! frpc's single-proxy and single-visitor command forms.
use anyhow::{bail, ensure, Context, Result};
use clap::{error::ErrorKind, Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Map, Value};
use std::path::Path;

const TYPES: &[&str] = &["tcp", "udp", "http", "https", "tcpmux", "stcp", "sudp", "xtcp"];
const PRIVATE: &[&str] = &["stcp", "sudp", "xtcp"];

#[derive(Clone, Copy)]
enum Kind { Text, Int, Bool, List, Pairs }
use Kind::*;

// Long option, shorthand, typed configuration path, value type, help.
type Field = (&'static str, Option<char>, &'static str, Kind, &'static str);
const COMMON: &[Field] = &[
    ("server-addr", Some('s'), "serverAddr", Text, "Gateway address (default 127.0.0.1)"),
    ("server-port", Some('P'), "serverPort", Int, "Gateway port (default 7000)"),
    ("protocol", Some('p'), "transport.protocol", Text, "Control transport: tcp, kcp, quic, websocket or wss"),
    ("tls-enable", None, "transport.tls.enable", Bool, "Enable gateway TLS (default true)"),
    ("tls-server-name", None, "transport.tls.serverName", Text, "TLS server name"),
    ("user", Some('u'), "user", Text, "Client namespace"),
    ("client-id", None, "clientID", Text, "Client identifier"),
    ("token", Some('t'), "auth.token", Text, "Gateway authentication token"),
    ("dns-server", None, "dnsServer", Text, "DNS server IP or IP:port (default system DNS)"),
    ("log-level", None, "log.level", Text, "Minimum level: trace, debug, info, warn or error"),
    ("log-file", None, "log.to", Text, "Log destination: console or a file path"),
    ("log-max-days", None, "log.maxDays", Int, "Daily archive retention in days (default 3)"),
    ("disable-log-color", None, "log.disablePrintColor", Bool, "Disable console colors"),
];
const DATA: &[Field] = &[
    ("ue", None, "transport.useEncryption", Bool, "Enable proxy payload encryption"),
    ("uc", None, "transport.useCompression", Bool, "Enable proxy payload compression"),
];
const PROVIDER: &[Field] = &[
    ("proxy-name", Some('n'), "name", Text, "Proxy name (required)"),
    ("local-ip", Some('i'), "localIP", Text, "Backend address (default 127.0.0.1)"),
    ("local-port", Some('l'), "localPort", Int, "Backend port (required)"),
    ("metadatas", None, "metadatas", Pairs, "Proxy metadata as KEY=VALUE pairs"),
    ("annotations", None, "annotations", Pairs, "Proxy annotations as KEY=VALUE pairs"),
    ("bandwidth-limit", None, "transport.bandwidthLimit", Text, "Bandwidth limit, e.g. 1MB"),
    ("bandwidth-limit-mode", None, "transport.bandwidthLimitMode", Text, "Apply bandwidth limiting on client or server"),
];
const PORT: &[Field] = &[("remote-port", Some('r'), "remotePort", Int, "Public port (0 allocates a port)")];
const DOMAIN: &[Field] = &[
    ("custom-domain", Some('d'), "customDomains", List, "Custom domains (comma-separated or repeated)"),
    ("sd", None, "subdomain", Text, "Subdomain of the gateway"),
];
const HTTP_AUTH: &[Field] = &[
    ("http-user", None, "httpUser", Text, "HTTP authentication username"),
    ("http-pwd", None, "httpPassword", Text, "HTTP authentication password"),
];
const HTTP_ROUTE: &[Field] = &[
    ("locations", None, "locations", List, "HTTP routing path prefixes"),
    ("host-header-rewrite", None, "hostHeaderRewrite", Text, "Rewrite the HTTP Host header"),
];
const MUX: &[Field] = &[("mux", None, "multiplexer", Text, "Multiplexer (httpconnect)")];
const SECRET: &[Field] = &[("sk", None, "secretKey", Text, "Shared visitor secret")];
const USERS: &[Field] = &[("allow-users", None, "allowUsers", List, "Users allowed to visit this proxy")];
const VISITOR: &[Field] = &[
    ("visitor-name", Some('n'), "name", Text, "Visitor name (required)"),
    ("server-name", None, "serverName", Text, "Target private proxy name (required)"),
    ("server-user", None, "serverUser", Text, "Target proxy owner's namespace"),
    ("bind-addr", None, "bindAddr", Text, "Visitor listen address (default 127.0.0.1)"),
    ("bind-port", None, "bindPort", Int, "Visitor listen port"),
];

fn groups(kind: &str, visitor: bool) -> Vec<&'static [Field]> {
    if visitor {
        let mut fields = vec![VISITOR, SECRET, DATA];
        if kind == "sudp" {
            const SOURCES: &[Field] = &[("max-sources", None, "rfrpMaxSources", Int,
                                         "Maximum active UDP sources for this visitor (1-128)")];
            fields.push(SOURCES);
        }
        return fields;
    }
    let mut fields = vec![PROVIDER, DATA];
    match kind {
        "tcp" | "udp" => fields.push(PORT),
        "http" => fields.extend([DOMAIN, HTTP_AUTH, HTTP_ROUTE]),
        "https" => fields.push(DOMAIN),
        "tcpmux" => fields.extend([DOMAIN, HTTP_AUTH, MUX]),
        _ => fields.extend([SECRET, USERS]),
    }
    fields
}

fn flag(name: &'static str) -> Arg {
    let arg = Arg::new(name).long(name);
    if name.contains('-') { arg.alias(name.replace('-', "_")) } else { arg }
}

fn switch(arg: Arg) -> Arg {
    arg.num_args(0..=1).require_equals(true).default_missing_value("true")
}

fn add_fields(mut command: Command, fields: &[Field], global: bool) -> Command {
    for &(name, short, _, kind, help) in fields {
        let mut arg = flag(name).help(help).global(global);
        if let Some(short) = short { arg = arg.short(short); }
        arg = match kind {
            Bool => switch(arg),
            List | Pairs => arg.action(ArgAction::Append).allow_hyphen_values(true),
            _ => arg.allow_hyphen_values(true),
        };
        command = command.arg(arg);
    }
    command
}

fn tree() -> Command {
    let mut root = Command::new("rfrpc").args_override_self(true)
        .arg(flag("mode").global(true).value_name("MODE").help("Select frp to run a direct command"))
        .arg(switch(flag("strict-config")).global(true).help("Strict frp configuration validation"))
        .arg(flag("allow-unsafe").global(true).value_name("FEATURE").help("Allow a named frp configuration feature"));
    for &kind in TYPES {
        let mut command = Command::new(kind).about(format!("Run one {kind} proxy"))
            .override_usage(format!("rfrpc --mode frp {kind} [OPTIONS]"))
            .args_override_self(true);
        command = add_fields(command, COMMON, true);
        for fields in groups(kind, false) { command = add_fields(command, fields, false); }
        if PRIVATE.contains(&kind) {
            let mut visitor = Command::new("visitor").about(format!("Run one {kind} visitor"))
                .override_usage(format!("rfrpc --mode frp {kind} visitor [OPTIONS]"))
                .after_help(format!("Example:\n  rfrpc --mode frp {kind} visitor -n reader --server-name demo --bind-port 9000 --sk KEY"))
                .args_override_self(true);
            for fields in groups(kind, true) { visitor = add_fields(visitor, fields, false); }
            command = command.subcommand(visitor);
        }
        root = root.subcommand(command);
    }
    root
}

pub(super) fn selected(args: &[String]) -> bool {
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--mode" | "--allow-unsafe" | "--allow_unsafe" => { args.next(); }
            "--strict-config" | "--strict_config" => {}
            "help" => return args.next().is_some_and(|s| TYPES.contains(&s)),
            _ if arg.starts_with("--mode=") || arg.starts_with("--strict-config=") ||
                 arg.starts_with("--strict_config=") || arg.starts_with("--allow-unsafe=") || arg.starts_with("--allow_unsafe=") => {}
            _ => return TYPES.contains(&arg),
        }
    }
    false
}

fn boolean(s: &str) -> Result<bool> {
    match s {
        "1" | "t" | "T" | "true" | "True" | "TRUE" => Ok(true),
        "0" | "f" | "F" | "false" | "False" | "FALSE" => Ok(false),
        _ => bail!("expected a boolean"),
    }
}

fn apply(target: &mut Value, args: &ArgMatches, fields: &[Field]) -> Result<()> {
    for &(name, _, path, kind, _) in fields {
        let Some(values) = args.get_many::<String>(name) else { continue };
        let mut value = Value::Null;
        let mut items = Vec::new();
        let mut pairs = Map::new();
        for raw in values {
            match kind {
                Text => value = raw.as_str().into(),
                Int => value = rfrp_config::compat::go_integer(raw).with_context(|| format!("--{name} requires an integer"))?.into(),
                Bool => value = boolean(raw).with_context(|| format!("invalid --{name}"))?.into(),
                List => items.extend(rfrp_config::compat::flag_list(raw).with_context(|| format!("invalid --{name} list"))?),
                Pairs => {
                    let entries = rfrp_config::compat::flag_pairs(raw).with_context(|| format!("invalid --{name} list"))?;
                    for entry in entries {
                        let (key, v) = entry.split_once('=').with_context(|| format!("--{name} requires KEY=VALUE"))?;
                        pairs.insert(key.into(), v.into());
                    }
                }
            }
        }
        if path.is_empty() { continue; }
        let mut slot = &mut *target;
        for part in path.split('.') { slot = &mut slot[part]; }
        *slot = match kind { List => items.into(), Pairs => pairs.into(), _ => value };
    }
    Ok(())
}

pub(super) async fn run(args: Vec<String>, shutdown: tokio_util::task::TaskTracker) -> Result<()> {
    let matches = match tree().try_get_matches_from(std::iter::once("rfrpc".to_owned()).chain(args)) {
        Ok(matches) => matches,
        Err(err) if err.kind() == ErrorKind::DisplayHelp => { err.print()?; return Ok(()); }
        // Unmatched arguments can be a credential. Only print trusted command help.
        Err(_) => bail!("invalid direct command arguments. Try 'rfrpc help <type>' or 'rfrpc help <type> visitor'"),
    };
    ensure!(matches.get_one::<String>("mode").is_some_and(|s| s == "frp"), "direct commands require --mode frp");
    let options = ["strict-config", "allow-unsafe"].into_iter().filter_map(|name| {
        let value = matches.get_one::<String>(name)?;
        let flag = if name == "strict-config" { "strict_config" } else { name };
        Some(format!("--{flag}={value}"))
    });
    let (_, options) = rfrp_config::compat::ConfigOptions::from_cli(options)?;
    let (kind, parent) = matches.subcommand().context("missing proxy type")?;
    let child = parent.subcommand().map(|(_, args)| args);
    if child.is_some() {
        for &(name, ..) in groups(kind, false).into_iter().flatten() {
            ensure!(!parent.contains_id(name), "place visitor options after 'visitor'");
        }
    }
    let args = child.unwrap_or(parent);
    let mut common = json!({"serverAddr":"127.0.0.1"});
    apply(&mut common, args, COMMON)?;
    let mut entry = json!({"name":"","type":kind});
    for fields in groups(kind, child.is_some()) { apply(&mut entry, args, fields)?; }
    common[if child.is_some() { "visitors" } else { "proxies" }] = json!([entry]);
    let config: super::config::Config = serde_json::from_value(common)
        .map_err(|_| anyhow::anyhow!("invalid port or field value for {kind}"))?;
    let mut config = config.complete(Path::new("command line"), options)?;
    config.kcp_shutdown = shutdown;
    config.log.start()?;
    let connector = super::tls::for_gateway(&config)?;
    super::run_frp(config, connector, "command line", None).await
}

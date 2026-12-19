//! Client management command recognition and dispatch. Help never contacts a running instance.
use super::{api_timeout, directory_status, help::{command_help, TIMEOUT_HELP}, local_status,
            management_config, paths, store_view, validate_status, Location};
use anyhow::{anyhow, ensure, Context, Result};
use rfrp_config::compat::ConfigOptions;
use std::{path::Path, time::Duration};

fn mutation_error(error: rfrp_management::Error) -> anyhow::Error {
    if matches!(error, rfrp_management::Error::Timeout) {
        return anyhow!("management request timed out; the operation may have been applied, check status before retrying");
    }
    error.into()
}

// Keep aliases and the read-only local allowlist identical in parsing
// and dispatch. Only local status commands may bypass file parsing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadQuery {
    Status, Session, Heartbeat, Keepalive, Paths, Datagrams,
}

impl ReadQuery {
    fn from_verb(verb: &str) -> Option<Self> {
        Some(match verb {
            "status" | "st" => Self::Status,
            "info" => Self::Session,
            "hb" | "heartbeat" | "heartbeats" => Self::Heartbeat,
            "ka" | "keepalive" | "keepalives" => Self::Keepalive,
            "path" | "paths" => Self::Paths,
            "dg" | "datagrams" => Self::Datagrams,
            _ => return None,
        })
    }
}

enum Parsed<'a> {
    Other,
    Help,
    Run(Arguments<'a>),
}

struct Arguments<'a> {
    verb: &'a str,
    query: Option<ReadQuery>,
    file: Option<&'a str>,
    mode: Option<&'a str>,
    directory: Option<&'a str>,
    name: Option<&'a str>,
    after: Option<&'a str>,
    kind: Option<&'a str>,
    grace: Option<&'a str>,
    preview: Option<&'a str>,
    timeout: Option<Duration>,
    local_only: bool,
    dry_run: bool,
    reload_dns: bool,
    json_output: bool,
    health: bool,
    tls2raw: bool,
    store_args: Vec<&'a str>,
}

fn inline_global(arg: &str) -> Option<(&str, &str)> {
    arg.split_once('=').filter(|(key, _)| matches!(*key, "-c" | "--config" | "--mode"))
}

fn parse(args: &[String]) -> Result<Parsed<'_>> {
    if matches!(args, [help, topic, sub] if help == "help" && topic == "store"
                && matches!(sub.as_str(), "get" | "list" | "ls" | "explain" | "add" | "set" | "rm" | "remove")) {
        println!("{}\n{TIMEOUT_HELP}", store_view::HELP);
        return Ok(Parsed::Help);
    }
    if let [help, topic] = args {
        if help == "help" {
            if let Some(text) = command_help(topic) { println!("{text}\n{TIMEOUT_HELP}"); return Ok(Parsed::Help); }
        }
    }
    let mut scan = args.iter();
    let verb = loop {
        match scan.next().map(String::as_str) {
            Some("-c" | "--config" | "--mode" | "-d" | "--config-dir") => { scan.next(); }
            Some(flag) if inline_global(flag).is_some() => continue,
            Some("--local") => continue,
            Some(cmd) if command_help(cmd).is_some() => break cmd,
            _ => return Ok(Parsed::Other),
        }
    };
    let mut json_output = false;
    let query = ReadQuery::from_verb(verb);
    let is_status = query == Some(ReadQuery::Status);
    let is_path = matches!(query, Some(ReadQuery::Paths | ReadQuery::Datagrams));
    let mut store_args = Vec::new();
    let (mut name, mut after, mut kind) = (None, None, None);
    let (mut file, mut mode, mut directory) = (None, None, None);
    let mut grace = None;
    let mut dry_run = false;
    let mut local_only = false;
    let mut reload_dns = false;
    let mut health = false;
    let mut tls2raw = false;
    let mut preview = None;
    let mut api_timeout = None;
    let mut seen_verb = false;
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        if let Some((key, value)) = inline_global(arg) {
            let field = if key == "--mode" { &mut mode } else { &mut file };
            ensure!(field.is_none(), "duplicate {verb} option");
            ensure!(!value.is_empty(), "missing option value");
            *field = Some(value);
            continue;
        }
        let field = match arg {
            cmd if cmd == verb && !seen_verb => { seen_verb = true; continue; }
            "--local" => {
                ensure!(!local_only, "duplicate --local");
                ensure!(query.is_some(),
                        "--local supports only st, info, hb, ka, path and dg");
                local_only = true;
                continue;
            }
            "-j" | "--json" if query.is_some() || matches!(verb, "store" | "reload" | "cfg" | "config-status" | "drain" | "stop") => { json_output = true; continue; }
            "--dry-run" if matches!(verb,"reload"|"store") => {
                ensure!(!dry_run, "duplicate --dry-run");
                dry_run = true;
                continue;
            }
            "--if-preview" if verb == "reload" => &mut preview,
            "--dns" if verb == "reload" => {
                ensure!(!reload_dns, "duplicate --dns");
                reload_dns = true;
                continue;
            }
            "-d" | "--config-dir" if is_status => &mut directory,
            "-H" | "--health" if is_status => {
                ensure!(!health, "duplicate --health");
                health = true;
                continue;
            }
            "-T" | "--tls2raw" if is_status => {
                ensure!(!tls2raw, "duplicate --tls2raw");
                tls2raw = true;
                continue;
            }
            option if option == "--api-timeout" || option.starts_with("--api-timeout=") => {
                ensure!(api_timeout.is_none(), "duplicate --api-timeout");
                let raw = option.strip_prefix("--api-timeout=").or_else(|| iter.next())
                    .context("missing --api-timeout value")?;
                api_timeout = Some(api_timeout::parse(raw)?);
                continue;
            }
            "-n" | "--name" if is_path || is_status => &mut name,
            "-t" | "--type" if is_status => &mut kind,
            value if (is_status || is_path) && value.starts_with("--name=") => {
                ensure!(name.is_none(), "duplicate visitor or status name");
                name = value.strip_prefix("--name=");
                continue;
            }
            value if is_status && value.starts_with("--type=") => {
                ensure!(kind.is_none(), "duplicate status type");
                kind = value.strip_prefix("--type=");
                continue;
            }
            value if (is_status || query == Some(ReadQuery::Datagrams)) && seen_verb && !value.starts_with('-') => {
                ensure!(name.is_none(), "duplicate visitor or status name");
                name = Some(value);
                continue;
            }
            "--after" if is_path => &mut after,
            "-g" | "--grace" if verb == "stop" => &mut grace,
            "--help" | "-h" => { println!("{}\n{TIMEOUT_HELP}", command_help(verb).unwrap()); return Ok(Parsed::Help); }
            "-c" | "--config" => &mut file,
            "--mode" => &mut mode,
            value if verb == "store" && seen_verb && matches!(value,"--if-revision"|"-f"|"--file") => {
                store_args.push(value);
                store_args.push(iter.next().filter(|v| !v.starts_with('-')).context("missing Store option value")?);
                continue;
            }
            value if verb == "store" && seen_verb && !value.starts_with('-') => {
                store_args.push(value);
                continue;
            }
            _ => anyhow::bail!("unexpected {verb} argument; see rfrpc help {verb}"),
        };
        ensure!(field.is_none(), "duplicate {verb} option");
        *field = Some(iter.next().filter(|v| !v.starts_with('-')).context("missing option value")?);
    }
    ensure!(!local_only || mode == Some("frp"), "--local requires --mode frp and raw frpc configuration paths");
    if is_status {
        let native_private = matches!(kind, Some("ptcp" | "pudp" | "vnet")) && mode != Some("frp");
        validate_status(name, kind.filter(|_| !native_private))?;
    }
    ensure!(!(health && tls2raw), "choose either --health or --tls2raw");
    Ok(Parsed::Run(Arguments {
        verb, query, file, mode, directory, name, after, kind, grace, preview, timeout: api_timeout,
        local_only, dry_run, reload_dns, json_output, health, tls2raw, store_args,
    }))
}

fn native_grace(value: &str) -> Result<u32> {
    let hint = "--grace requires positive seconds or a duration such as 500ms, 30s or 2m";
    let millis = if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) {
        value.parse::<u32>().ok().and_then(|s| s.checked_mul(1000))
    } else {
        api_timeout::parse(value).ok().and_then(|d| d.as_millis().try_into().ok())
    };
    millis.filter(|n| *n != 0).context(hint)
}

pub(crate) async fn command(args: &[String], options: ConfigOptions) -> Result<bool> {
    let Arguments {
        verb, query, file, mode, directory, name, after, kind, grace, preview, timeout: api_timeout,
        local_only, dry_run, reload_dns, json_output, health, tls2raw, store_args,
    } = match parse(args)? {
        Parsed::Other => return Ok(false),
        Parsed::Help => return Ok(true),
        Parsed::Run(args) => args,
    };
    let timeout = api_timeout.unwrap_or(Duration::from_secs(30));
    let is_status = query == Some(ReadQuery::Status);
    if let Some(dir) = directory {
        ensure!(!tls2raw, "--tls2raw requires a single configuration file");
        ensure!(!health, "--health requires a single configuration file");
        ensure!(name.is_none() && kind.is_none(), "status filters require a single configuration file");
        ensure!(file.is_none(), "status accepts either -c or --config-dir");
        ensure!(!dir.is_empty(), "missing configuration directory");
        directory_status::show(Path::new(dir), mode, options.strict, local_only, timeout, json_output).await?;
        return Ok(true);
    }
    let path = match file {
        Some(file) => Path::new(file).to_owned(),
        None if mode.is_none() => rfrp_config::discovery::find("rfrpc")?.with_context(|| format!("{verb} requires -c <FILE>"))?,
        None => anyhow::bail!("{verb} requires -c <FILE>"),
    };
    let selected = rfrp_config::select(mode, &path)?;
    let path = match selected {
        rfrp_config::Selection::Native(path) => {
            ensure!(!reload_dns, "--dns requires frp mode");
            ensure!(is_status || matches!(verb, "info" | "reload" | "store" | "drain" | "stop"), "{verb} requires frp mode");
            // Explicit native mode identifies a running instance by path,
            // even during a failed edit. The listener enforces its startup
            // policy and reads any reload candidate from its own file.
            if mode.is_none() {
                ensure!(rfrp_native::config::ClientConfig::local_status_enabled(&path)?,
                        "native client management is disabled by local_status = false");
            }
            let address = crate::native_admin::address(&path)?;
            if matches!(verb, "drain" | "stop") {
                let grace_ms = if verb == "stop" { Some(grace.map(native_grace).transpose()?.unwrap_or(0)) } else { None };
                let grace = Duration::from_millis(grace_ms.unwrap_or(0).into());
                let timeout = api_timeout.unwrap_or_else(|| timeout.max(grace + Duration::from_secs(3)));
                crate::native_admin::lifecycle(&address, timeout, grace_ms, json_output).await?;
                return Ok(true);
            }
            if verb == "store" {
                store_view::native(&address, &store_args, timeout, dry_run, json_output).await?;
                return Ok(true);
            }
            if verb == "reload" {
                crate::native_admin::reload(&address, timeout, dry_run, preview, json_output).await?;
                return Ok(true);
            }
            let mut report = if health {
                crate::native_admin::health(&address, timeout).await?
            } else {
                crate::native_admin::read(&address, timeout).await?
            };
            if is_status && (name.is_some() || kind.is_some()) {
                let rows = report["services"].as_array_mut().context("invalid native services")?;
                rows.retain(|row| kind.is_none_or(|ty| row["type"].as_str() == Some(ty))
                    && name.is_none_or(|n| row["name"].as_str() == Some(n)));
                if let Some(access) = report["access"].as_array_mut() {
                    access.retain(|row| kind.is_none_or(|ty| row["type"].as_str()==Some(ty))
                        && name.is_none_or(|n|row["service"].as_str()==Some(n)));
                }
            }
            if tls2raw {
                print_status(crate::native_admin::groups(&mut report)?, kind, json_output, false, true)?;
            } else if health && !json_output {
                crate::native_admin::print_health(&report)?;
            } else {
                crate::native_admin::print(&mut report, verb == "info", json_output)?;
            }
            return Ok(true);
        }
        rfrp_config::Selection::Frp(path) => {
            ensure!(verb != "drain", "drain requires native mode. For frp mode use 'rfrpc stop -g 10'");
            ensure!(verb != "stop" || !json_output, "stop -j requires native mode");
            ensure!(verb != "store" || (!dry_run && !store_args.iter().any(|a| a.starts_with('-'))),
                "Store write options require native mode");
            if is_status { validate_status(name, kind)?; }
            path
        }
    };
    ensure!(verb != "reload" || (!dry_run && preview.is_none() && !json_output),
            "--dry-run, --if-preview and reload -j require native mode");
    let Location { web, local } = management_config(&path, options.strict, local_only)?;
    if !web.enabled() {
        ensure!(query.is_some(), "{verb} requires webServer.port");
        ensure!(local != Some(false), "local client management is disabled by rfrpLocalStatus = false");
    }
    ensure!(!timeout.is_zero(), "client management request timed out before sending");
    let client = web.enabled().then(|| web.management_client()).transpose()?.map(|c| c.with_timeout(timeout));
    let web_client = || client.as_ref().with_context(|| format!("{verb} requires webServer.port"));
    use local_status::{read, Query};
    if let Some(value) = grace {
        let seconds = value.parse::<u32>().ok()
            .filter(|s| (1..=20).contains(s) && value.bytes().all(|b| b.is_ascii_digit()))
            .context("--grace requires 1 to 20 seconds")?;
        let outcome = web_client()?.drain(seconds * 1000).await.map_err(mutation_error)?;
        let label = match outcome {
            crate::DrainOutcome::Drained => "drained",
            crate::DrainOutcome::TimedOut => "timed_out",
            crate::DrainOutcome::Disconnected => "disconnected",
        };
        println!("stop success ({label})");
    } else if matches!(verb, "cfg" | "config-status") {
        let data = web_client()?.config_status().await.map_err(|err| match err {
            rfrp_management::Error::NotFound => anyhow!("cfg requires an rfrpc with /api/config/status"),
            other => other.into(),
        })?;
        print_config_status(data, json_output)?;
    } else if verb == "info" {
        let session = match &client {
            None => read(&path, timeout, Query::Session {}).await?,
            Some(client) => client.control_session().await.map_err(|err| match err {
                rfrp_management::Error::NotFound => anyhow!("info requires an rfrpc with /api/session. Try 'rfrpc st' for frpc"),
                other => other.into(),
            })?,
        };
        if json_output {
            println!("{}", serde_json::to_string(&session)?);
        } else {
            let text = |s: Option<&str>| s.unwrap_or("-").escape_debug().to_string();
            let number = |n: Option<u64>| n.map_or_else(|| "-".into(), |v| v.to_string());
            println!("Control phase       {}\nTransport           {} ({})\nOnline (s)          {}",
                     session.phase.escape_debug(), text(session.transport_protocol.as_deref()),
                     text(session.wire_protocol.as_deref()), number(session.online_seconds));
            println!("Login attempts      {}\nSuccessful logins   {}\nReconnects          {}\nFailed attempts     {}\nConsecutive failures {}",
                     session.attempts, session.successful_logins, session.reconnects,
                     session.failed_attempts, session.consecutive_failures);
            println!("Last failure        {}\nRetry (ms)          {}\nLogin fail exit     {}\nApplied revision    {}",
                     text(session.last_failure.as_deref()), number(session.retry_in_ms), session.login_fail_exit,
                     session.applied_revision);
            if let (Some(revision), Some(custom)) = (session.dns_revision, session.custom_dns) {
                println!("DNS revision        {revision} ({})", if custom { "custom" } else { "system" });
            }
            if let Some(work) = session.work_credentials {
                println!("Work credentials    {} pending, {} acquired, {} failed, {} retries, {} recovered",
                         work.pending, work.acquired, work.failed, work.retries, work.recovered);
            }
        }
    } else if verb == "store" {
        store_view::show(web_client()?, &store_args, json_output).await?;
    } else if query == Some(ReadQuery::Heartbeat) {
        let data = match &client {
            None => read(&path, timeout, Query::Heartbeat {}).await?,
            Some(client) => client.heartbeat().await.map_err(|err| match err {
                rfrp_management::Error::NotFound => anyhow!("hb requires rfrpc with /api/heartbeat. Try 'rfrpc st' for frpc"),
                other => other.into(),
            })?,
        };
        if json_output {
            println!("{}", serde_json::to_string(&data)?);
        } else if let Some(hb) = &data.heartbeat {
            let number = |n: Option<u64>, absent: &str| n.map_or_else(|| absent.to_owned(), |v| v.to_string());
            println!("TRANSPORT\tWIRE\tEVERY(s)\tLIMIT(s)\tSENT\tPONG\tAUTH FAIL\tAGE(ms)\tLEFT(ms)");
            println!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                data.transport_protocol.as_deref().unwrap_or("-").escape_debug(),
                data.wire_protocol.as_deref().unwrap_or("-").escape_debug(),
                number(hb.interval_seconds, "off"), number(hb.timeout_seconds, "off"),
                hb.sent, hb.received, hb.auth_failures, number(hb.last_pong_ms_ago, "-"),
                number(hb.remaining_ms, "off"));
        } else {
            println!("No active control session");
        }
    } else if query == Some(ReadQuery::Keepalive) {
        let data = match &client {
            None => read(&path, timeout, Query::Keepalive {}).await?,
            Some(client) => client.keepalive().await?,
        };
        let probe = &data["keepalive"];
        if json_output {
            println!("{}", serde_json::to_string(&data)?);
        } else if data["connected"] != true {
            println!("No active control session");
        } else if probe.is_null() {
            println!("No yamux keepalive on this session");
        } else {
            let number = |key: &str| probe[key].as_u64().map_or_else(|| "-".into(), |v| v.to_string());
            println!("TRANSPORT\tWIRE\tEVERY(s)\tSENT\tACK\tAGE(ms)\tPENDING(ms)");
            println!("{}\t{}\t{}\t{}\t{}\t{}\t{}",
                data["transport_protocol"].as_str().unwrap_or("-").escape_default(),
                data["wire_protocol"].as_str().unwrap_or("-").escape_default(),
                number("interval_seconds"), number("sent"), number("acknowledged"),
                number("last_ack_ms_ago"), number("pending_ms"));
        }
    } else if matches!(query, Some(ReadQuery::Paths | ReadQuery::Datagrams)) {
        ensure!(name.is_none() || after.is_none(), "--name and --after cannot be used together");
        ensure!(name != Some("") && after != Some(""), "empty path filter");
        if query == Some(ReadQuery::Datagrams) {
            let data = match &client {
                None => read(&path, timeout, Query::Datagrams {
                    name: name.map(str::to_owned), after: after.map(str::to_owned),
                }).await?,
                Some(client) => client.datagrams(name, after).await?,
            };
            paths::print_datagrams(&data, json_output)?;
            return Ok(true);
        }
        let data = match &client {
            None => read(&path, timeout, Query::Paths {
                name: name.map(str::to_owned), after: after.map(str::to_owned)
            }).await?,
            Some(client) => client.paths(name, after).await?,
        };
        paths::print(&data, json_output)?;
    } else if is_status {
        let groups: rfrp_management::Status = match &client {
            None if name.is_some() || kind.is_some() => read(&path, timeout, Query::FilteredStatus {
                name: name.map(str::to_owned), kind: kind.map(str::to_owned),
            }).await?,
            None => read(&path, timeout, Query::Status {}).await?,
            Some(client) => client.filtered_proxy_status(name, kind).await?,
        };
        print_status(groups, kind, json_output, health, tls2raw)?;
    } else {
        match verb {
            "reload" if reload_dns => web_client()?.reload_with_dns(options.strict).await.map_err(|err| match err {
                rfrp_management::Error::NotFound => anyhow!("--dns requires an rfrpc with /api/reload/dns"),
                other => mutation_error(other),
            })?,
            "reload" => web_client()?.reload(options.strict).await.map_err(mutation_error)?,
            "stop" => web_client()?.stop().await.map_err(mutation_error)?,
            _ => anyhow::bail!("unsupported management command"),
        }
        println!("{verb} success");
    }
    Ok(true)
}

fn print_config_status(data: rfrp_management::ConfigStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(&data)?);
        return Ok(());
    }
    let state = serde_json::to_value(&data)?;
    println!("SAVE\tHTTP\tSAVES\tRELOAD\tRELOADS\tACCEPTED\tPENDING\tDESIRED\tAPPLIED");
    println!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        state["save"].as_str().unwrap_or("-"),
        data.save_http_status.map_or_else(|| "-".into(), |n| n.to_string()),
        data.save_attempts, state["reload"].as_str().unwrap_or("-"), data.reload_attempts,
        data.reload_revision.map_or_else(|| "-".into(), |n| n.to_string()),
        if data.pending_reload { "yes" } else { "no" },
        data.desired_revision, data.applied_revision);
    Ok(())
}

fn print_status(groups: rfrp_management::Status, kind: Option<&str>, json_output: bool, health: bool, tls2raw: bool) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string(&groups)?);
    } else if tls2raw {
        println!("NAME\tTYPE\tSTATUS\tTLS OK\tTLS FAIL\tTLS TIMEOUT\tDIAL OK\tDIAL FAIL\tDIAL TIMEOUT");
        for row in groups.values().flatten().filter(|row| row.plugin == "tls2raw") {
            let mut fields = vec![row.name.escape_debug().to_string(), row.kind.escape_debug().to_string(),
                row.status.escape_debug().to_string()];
            for key in ["handshake_ok", "handshake_failed", "handshake_timeout", "dial_ok", "dial_failed", "dial_timeout"] {
                let value = row.extra.get("tls2raw").and_then(|stats| stats[key].as_u64());
                fields.push(value.map_or_else(|| "-".to_owned(), |n| n.to_string()));
            }
            println!("{}", fields.join("\t"));
        }
    } else if health {
        println!("NAME\tTYPE\tSTATUS\tPROBE\tHEALTH\tFAILS\tLIMIT\tLAST\tHTTP\tMS\tAGE(ms)\tHOPS\tCROSS");
        for row in groups.values().flatten() {
            let mut fields = vec![row.name.escape_debug().to_string(), row.kind.escape_debug().to_string(),
                row.status.escape_debug().to_string()];
            for key in ["type", "state", "consecutive_failures", "max_failed", "last_result",
                        "http_status", "last_duration_ms", "last_check_ms_ago", "redirects", "cross_origin"] {
                let value = row.extra.get("health").and_then(|h| h.get(key));
                fields.push(match value {
                    Some(serde_json::Value::String(s)) => s.escape_debug().to_string(),
                    Some(serde_json::Value::Number(n)) => n.to_string(),
                    Some(serde_json::Value::Bool(b)) => b.to_string(),
                    _ => "-".into(),
                });
            }
            println!("{}", fields.join("\t"));
        }
    } else {
        let registration = groups.values().flatten().any(|row| row.extra.contains_key("registration"));
        let suffix = if registration { "\tATTEMPTS\tRETRY(ms)" } else { "" };
        let direct = kind == Some("xtcp") && groups.values().flatten().any(|r| r.extra.contains_key("xtcp_provider"));
        let provider = if direct { "\tQUIC\tKCP\tSTREAMS\tTWO-WAY\tRX(B)\tTX(B)\tTIMEOUTS\tLAST-CLOSE\tNAT\tBEHAVIOR" } else { "" };
        println!("NAME\tTYPE\tSTATUS\tLOCAL\tPLUGIN\tREMOTE\tERROR{provider}{suffix}");
        for row in groups.values().flatten() {
            let columns = [&row.name, &row.kind, &row.status, &row.local_addr,
                &row.plugin, &row.remote_addr, &row.err].map(|s| s.escape_debug().to_string());
            let mut line = columns.join("\t");
            if direct {
                let counters = row.extra.get("xtcp_provider");
                for key in ["/tunnels/quic/active", "/tunnels/kcp/active", "/streams/active",
                            "/streams/two_way", "/streams/received_bytes", "/streams/sent_bytes", "/tunnels/timeouts"] {
                    let value = counters.and_then(|v| v.pointer(key)).and_then(serde_json::Value::as_u64);
                    line.push('\t');
                    line.push_str(&value.map_or_else(|| "-".to_owned(), |v| v.to_string()));
                }
                for key in ["/tunnels/last_close", "/nat/nat_type", "/nat/behavior"] {
                    let value = counters.and_then(|v| v.pointer(key)).and_then(|v| v.as_str());
                    line.push('\t');
                    line.push_str(&value.unwrap_or("-").escape_debug().to_string());
                }
            }
            if registration {
                for key in ["attempts", "retry_in_ms"] {
                    let value = row.extra.get("registration").and_then(|reg| reg[key].as_u64());
                    line.push('\t');
                    line.push_str(&value.map_or_else(|| "-".to_owned(), |v| v.to_string()));
                }
            }
            println!("{line}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_options_work_on_either_side_of_status() {
        for line in [
            "-c agent.toml st -n demo --mode=native",
            "--mode=native --config=agent.toml status --name demo",
            "st --mode native -c=agent.toml --name=demo",
        ] {
            let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
            let Parsed::Run(cmd) = parse(&args).unwrap() else { panic!("{line}") };
            assert!(cmd.query == Some(ReadQuery::Status));
            assert_eq!(cmd.file, Some("agent.toml"));
            assert_eq!(cmd.mode, Some("native"));
            assert_eq!(cmd.name, Some("demo"));
        }
        for line in ["-c a st --config=b", "--mode=native st --mode frp", "--config= st"] {
            let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
            assert!(parse(&args).is_err(), "{line}");
        }
    }
}

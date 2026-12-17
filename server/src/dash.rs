//! Remote, read-only frps v2 dashboard queries. Local IPC is independent.
use anyhow::{bail, ensure, Context, Result};
use clap::{value_parser, Arg, ArgAction, ArgMatches, Command};
use rfrp_management::{compat::dashboard::Query, Client, Error, LiveQuery};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, time::Duration};

#[derive(Deserialize)]
struct Location {
    #[serde(rename = "webServer")]
    web: Web,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Web {
    #[serde(default)]
    addr: String,
    port: u16,
    #[serde(default)]
    user: String,
    #[serde(default)]
    password: String,
    tls: Option<Tls>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Tls {
    trusted_ca_file: PathBuf,
    server_name: String,
}

fn client(args: &ArgMatches) -> Result<Client> {
    let path = args.get_one::<PathBuf>("config").context("specify -c FILE, see 'rfrps help dash'")?;
    let mode = args.get_one::<String>("mode").map(String::as_str);
    let path = rfrp_config::resolve(mode, path)?;
    // Never instantiate the server, load its private key, or run credentials
    // helpers just to locate the web listener.
    let Location { web } = rfrp_config::compat::read_root(&path, rfrp_config::compat::Role::Server, true)
        .map_err(|_| anyhow::anyhow!("invalid frps dashboard configuration, check webServer and --mode frp"))?;
    ensure!(web.port != 0, "webServer.port is disabled");
    let host = match web.addr.as_str() {
        "" | "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        value => value,
    };
    let client = if let Some(tls) = web.tls {
        let ca = (!tls.trusted_ca_file.as_os_str().is_empty()).then_some(tls.trusted_ca_file.as_path());
        let name = if tls.server_name.is_empty() { host } else { &tls.server_name };
        Client::https(host, web.port, name, ca)?
    } else {
        Client::http(host, web.port).context("dashboard HTTP requires loopback, use HTTPS for remote access")?
    };
    Ok(client.with_auth(&web.user, &web.password)?.with_timeout(Duration::from_secs(10)))
}

fn list(command: Command) -> Command {
    command
        .arg(Arg::new("search").short('q').long("search").help("Search the dashboard"))
        .arg(Arg::new("page").long("page").value_parser(value_parser!(u64).range(1..)).help("Page number (default 1)"))
        .arg(Arg::new("size").short('n').long("page-size").value_parser(value_parser!(u16).range(1..=200))
            .help("Rows per page (default 50, maximum 200)"))
}

fn records(command: Command) -> Command {
    list(command)
        .arg(Arg::new("user").short('u').long("user").help("Exact user. Use --user= for the unnamed user"))
        .arg(Arg::new("client").short('C').long("client").help("Exact client ID"))
        .arg(Arg::new("status").short('s').long("status").value_parser(["all", "online", "offline"])
            .help("Show online or retained offline records"))
}

fn live(command: Command) -> Command {
    command
        .arg(Arg::new("kind").short('t').long("type").value_parser(rfrp_management::PROXY_TYPES)
            .help("Exact proxy type, independent of control transport"))
        .arg(Arg::new("user").short('u').long("user").help("Exact user. Use --user= for the unnamed user"))
        .arg(Arg::new("client").short('C').long("client").help("Exact client ID"))
        .arg(Arg::new("instance").long("instance").help("Require the gateway instance ID returned by the last query"))
        .arg(Arg::new("cursor").long("cursor").help("Continue with the same filters and next_cursor"))
}

fn command() -> Command {
    Command::new("dash").bin_name("rfrps dash").disable_help_subcommand(true)
        .about("Read the frps v0.72.0 or rfrps v2 dashboard (alias: dashboard)")
        .arg(Arg::new("config").short('c').long("config").value_name("FILE").global(true)
            .value_parser(value_parser!(PathBuf)).help("frp launch file, or raw frps config with --mode frp"))
        .arg(Arg::new("mode").long("mode").value_parser(["frp"]).global(true)
            .help("Read webServer from a raw frps configuration"))
        .arg(Arg::new("json").short('j').long("json").action(ArgAction::SetTrue).global(true)
            .help("Output JSON without arbitrary annotations or metadata"))
        .arg(Arg::new("output").short('o').long("output").value_parser(["json"]).global(true)
            .help("Output format"))
        .subcommand(Command::new("info").visible_alias("status").about("Show gateway status (default)"))
        .subcommand(list(Command::new("users").visible_alias("user").about("List users and retained record counts")))
        .subcommand(records(Command::new("clients").visible_alias("client")
            .about("List clients or inspect a client by its full key"))
            .arg(Arg::new("run").long("run-id").help("Exact run ID"))
            .arg(Arg::new("key").value_name("KEY").conflicts_with_all(["client","run","status","search","page","size"])
                .help("Full key from the list. Add -u USER to disambiguate")))
        .subcommand(records(Command::new("proxies").visible_alias("proxy")
            .about("List mappings or inspect a proxy by its full name"))
            .arg(Arg::new("kind").short('t').long("type")
                .value_parser(rfrp_management::PROXY_TYPES))
            .arg(Arg::new("name").value_name("NAME").conflicts_with_all(["client","user","status","kind","search","page","size"])))
        .subcommand(Command::new("traffic").visible_alias("tr").about("Show seven days of traffic, oldest first")
            .arg(Arg::new("name").value_name("NAME").required(true)))
        .subcommand(live(Command::new("mappings").visible_alias("map")
            .about("Show active mapping IDs and UDP source and drop counters (-j) on an authenticated rfrps dashboard"))
            .arg(Arg::new("port").short('p').long("port").value_parser(value_parser!(u16).range(1..))))
        .subcommand(live(Command::new("connections").visible_alias("conn")
            .about("Show individual connections on an authenticated rfrps dashboard"))
            .arg(Arg::new("withdrawn").short('w').long("withdrawn").action(ArgAction::SetTrue)
                .help("Only connections whose original mapping was withdrawn"))
            .arg(Arg::new("port").short('p').long("port").value_parser(value_parser!(u16).range(1..))
                .help("Original public ingress port, including withdrawn mappings"))
            .arg(Arg::new("mapping").short('M').long("mapping").value_parser(value_parser!(u64).range(1..)))
            .arg(Arg::new("id").value_name("ID").value_parser(value_parser!(u64).range(1..))
                .conflicts_with_all(["user","client","cursor","mapping","port","kind","withdrawn"])))
        .after_help("Examples\n  rfrps dash --mode frp -c frps.toml\n  rfrps dash client -c launch.toml -s online\n  rfrps dash proxy -c launch.toml -u east -C edge\n  rfrps dash tr east.app -c launch.toml -j\n  rfrps dash map -p 6000 -c launch.toml\n  rfrps dash conn -M 2 -c launch.toml\n\nPlain HTTP requires loopback. For HTTPS configure webServer.tls.serverName and trustedCaFile.\nUse a viewer account where possible. The map and conn extensions require rfrps.")
}

fn cell(v: &Value) -> String {
    match v {
        Value::String(s) if !s.is_empty() => s.escape_debug().to_string(),
        Value::Number(_) | Value::Bool(_) => v.to_string(),
        _ => "-".into(),
    }
}

fn table(data: &Value, fields: &[(&str, &str)]) {
    println!("{}", fields.iter().map(|(title,_)| *title).collect::<Vec<_>>().join("\t"));
    let items = data.get("items").or_else(|| data.get("history")).and_then(Value::as_array);
    let rows = items.map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(data));
    for row in rows {
        let cells: Vec<_> = fields.iter().map(|(_,key)| cell(row.pointer(key).unwrap_or(&Value::Null))).collect();
        println!("{}", cells.join("\t"));
    }
    if let (Some(total), Some(page), Some(size)) =
        (data["total"].as_u64(), data["page"].as_u64(), data["pageSize"].as_u64()) {
        let next = if page * size < total { format!("  Next --page {}", page + 1) } else { String::new() };
        println!("Page {page}  Total {total}{next}");
    }
    if let Some(instance) = data["instance_id"].as_str() {
        println!("Instance {}", instance.escape_debug());
        if let Some(cursor) = data["next_cursor"].as_str() {
            println!("Next --cursor {}", cursor.escape_debug());
        }
    }
}

async fn live_read(api: &Client, command: &str, args: &ArgMatches) -> Result<Value> {
    let get = |key| args.get_one::<String>(key).map(String::as_str);
    let mut q = LiveQuery {
        client: get("client"), user: get("user"), cursor: get("cursor"), instance: get("instance"),
        ..Default::default()
    };
    q.port = args.get_one::<u16>("port").copied();
    q.kind = get("kind");
    if command == "mappings" {
        return Ok(json!(api.live_mappings(q).await?));
    }
    q.mapping = args.get_one::<u64>("mapping").copied();
    q.withdrawn = args.get_flag("withdrawn");
    if let Some(id) = args.get_one::<u64>("id") {
        return Ok(json!(api.live_connection(*id, q).await?));
    }
    Ok(json!(api.live_connections(q).await?))
}

fn query(args: &ArgMatches) -> Query<'_> {
    let get = |name| args.try_get_one::<String>(name).ok().flatten().map(String::as_str);
    Query {
        page: args.get_one::<u64>("page").copied().unwrap_or(1),
        page_size: args.get_one::<u16>("size").copied().unwrap_or(50),
        user: get("user"), search: get("search"), client_id: get("client"),
        run_id: get("run"), kind: get("kind"),
        online: match get("status") { Some("online") => Some(true), Some("offline") => Some(false), _ => None },
    }
}

pub(super) async fn handle(input: &[String]) -> Result<bool> {
    let help = input.first().is_some_and(|arg| arg == "help");
    let Some((name, tail)) = input[usize::from(help)..].split_first() else { return Ok(false) };
    if !matches!(name.as_str(), "dash" | "dashboard") { return Ok(false); }
    let argv = std::iter::once("dash").chain(tail.iter().map(String::as_str))
        .chain((help || tail.is_empty()).then_some("--help"));
    let parsed = match command().try_get_matches_from(argv) {
        Ok(parsed) => parsed,
        Err(err) if err.kind() == clap::error::ErrorKind::DisplayHelp => {
            print!("{err}");
            return Ok(true);
        }
        Err(_) => bail!("invalid dashboard arguments, see 'rfrps help dash'"),
    };
    let api = client(&parsed)?;
    let (action, args) = parsed.subcommand().unwrap_or(("info", &parsed));
    let (data, fields): (Value, &[(&str, &str)]) = match action {
        "info" => (json!(api.dashboard_info().await?), &[("VERSION","/version"), ("PORT","/config/bindPort"),
            ("CLIENTS","/status/clientCounts"), ("CONNS","/status/curConns"),
            ("IN(B)","/status/totalTrafficIn"), ("OUT(B)","/status/totalTrafficOut")]),
        "users" => (json!(api.dashboard_users(query(args)).await?), &[("USER","/user"),
            ("CLIENTS","/clientCount"), ("PROXIES","/proxyCount")]),
        "clients" => if let Some(key) = args.get_one::<String>("key") {
            let detail = match api.dashboard_client(key, query(args).user).await {
                Err(Error::Conflict(409)) => bail!("ambiguous client key (HTTP 409), add -u USER or --user="),
                other => other?,
            };
            (json!(detail), &[("KEY","/key"), ("USER","/user"),
                ("CLIENT","/clientID"), ("STATUS","/status/phase"), ("PROXIES","/status/proxyCount"),
                ("CONNS","/status/curConns"), ("RUN","/runID")])
        } else {
            (json!(api.dashboard_clients(query(args)).await?), &[("KEY","/key"), ("USER","/user"), ("CLIENT","/clientID"),
                ("ONLINE","/online"), ("WIRE","/wireProtocol"), ("RUN","/runID")])
        },
        "proxies" => {
            let data = if let Some(name) = args.get_one::<String>("name") {
                json!(api.dashboard_proxy(name).await?)
            } else { json!(api.dashboard_proxies(query(args)).await?) };
            (data, &[("NAME","/name"), ("TYPE","/spec/type"), ("PORT","/spec/remotePort"), ("USER","/user"),
                ("CLIENT","/clientID"), ("STATUS","/status/phase"), ("CONNS","/status/curConns"),
                ("IN(B)","/status/todayTrafficIn"), ("OUT(B)","/status/todayTrafficOut")])
        }
        "traffic" => (json!(api.dashboard_traffic(args.get_one::<String>("name").context("missing proxy name")?).await?),
            &[("DATE","/date"),("IN(B)","/trafficIn"), ("OUT(B)","/trafficOut")]),
        "mappings" | "connections" => {
            let data = live_read(&api, action, args).await
                .context("live queries require an authenticated rfrps dashboard, try 'dash proxy' for frps")?;
            if parsed.get_flag("json") || parsed.contains_id("output") { println!("{data}"); }
            else if action == "mappings" {
                table(&data, &[("ID","/id"),("NAME","/name"),("USER","/user"),("CLIENT","/client_id"),
                    ("TYPE","/type"),("PORT","/port")]);
            } else {
                let view = if data["connection"].is_object() { &data["connection"] } else { &data };
                table(view, &[("ID","/id"),("MAPPING","/mapping_id"),("PROXY","/proxy"),("USER","/user"),
                    ("CLIENT","/client_id"),("TYPE","/type"),("PORT","/port"),("PEER","/peer")]);
            }
            return Ok(true);
        }
        _ => bail!("unknown dashboard resource"),
    };
    if parsed.get_flag("json") || parsed.contains_id("output") { println!("{data}"); }
    else { table(&data, fields); }
    Ok(true)
}

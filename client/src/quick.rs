//! Native CLI adapter. Build a candidate through the normal config validator.
//! Only commit after the gateway accepted every requested mapping.
use anyhow::{bail, ensure, Context, Result};
use clap::{Arg, ArgAction, ArgMatches, Command};
use rfrp_config::discovery;
use rfrp_native::{config::ClientConfig, private_file, token};
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
};
use toml_edit::{value, ArrayOfTables, DocumentMut, Table};
use zeroize::Zeroizing;

pub(super) fn selected(args: &[String]) -> bool {
    if args == ["help", "map"] {
        return true;
    }
    if !args.first().is_some_and(|s| s.starts_with('-')) {
        return false;
    }
    args.iter().any(|arg| {
        matches!(
            arg.split('=').next().unwrap_or_default(),
            "-s" | "-P"
                | "-m"
                | "-l"
                | "-r"
                | "-i"
                | "-n"
                | "-p"
                | "--server"
                | "--server-port"
                | "--map"
                | "--local-port"
                | "--remote-port"
                | "--local-ip"
                | "--name"
                | "--protocol"
                | "--key-stdin"
                | "--key-file"
                | "--save"
                | "--no-save"
        )
    })
}

fn command() -> Command {
    let flag = |name: &'static str, short, help: &'static str| {
        Arg::new(name).long(name).short(short).help(help)
    };
    Command::new("rfrpc").about("Publish native TCP services over TLS 1.3")
        .arg(flag("server",'s',"Gateway hostname or IP, optionally with port"))
        .arg(flag("server-port",'P',"Control port (default 7443)"))
        .arg(flag("map",'m',"REMOTE:[HOST:]LOCAL[/tcp] (repeatable)").action(ArgAction::Append)
            .conflicts_with_all(["local-port","remote-port","local-ip"]))
        .arg(flag("local-port",'l',"Local TCP port"))
        .arg(flag("remote-port",'r',"Gateway port (defaults to local port)").requires("local-port"))
        .arg(flag("local-ip",'i',"Local backend (default 127.0.0.1)").requires("local-port"))
        .arg(flag("name",'n',"Name of a single mapping"))
        .arg(flag("protocol",'p',"Native service protocol").value_parser(["tcp"]))
        .arg(flag("config",'c',"Existing native token configuration"))
        .arg(Arg::new("key-file").long("key-file").help("Read a private Connection Key file"))
        .arg(Arg::new("key-stdin").long("key-stdin").action(ArgAction::SetTrue)
            .conflicts_with("key-file").help("Read one Connection Key line from stdin"))
        .arg(Arg::new("no-save").long("no-save").action(ArgAction::SetTrue).help("Do not save configuration"))
        .arg(Arg::new("save").long("save").action(ArgAction::SetTrue)
            .conflicts_with("no-save").help("Append new mappings to the existing TOML after registration"))
        .after_help("rfrpc -s 192.168.1.3 -m 6000:8080\nFirst use creates rfrpc.toml. Existing mappings are replaced for this run only.\nGateway ports may be reachable from other networks. Keep the Connection Key private.")
}

fn port(text: &str) -> Result<u16> {
    let n = text.parse::<u16>().context("expected port 1..65535")?;
    ensure!(n != 0, "port zero is not supported");
    Ok(n)
}

fn endpoint(host: &str, n: u16) -> Result<String> {
    ensure!(
        !host.is_empty() && !host.chars().any(|c| c.is_whitespace() || c.is_control()),
        "invalid host"
    );
    if host.contains(':') {
        let ip = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::Ipv6Addr>()?;
        return Ok(format!("[{ip}]:{n}"));
    }
    ensure!(
        host.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c)),
        "invalid host"
    );
    Ok(format!("{host}:{n}"))
}

fn address(host: &str, control: Option<&str>) -> Result<String> {
    if host.contains(':') && !host.ends_with(']') {
        let (host, n) = host.rsplit_once(':').unwrap();
        ensure!(
            control.is_none() && (!host.contains(':') || host.ends_with(']')),
            "duplicate port or unbracketed IPv6"
        );
        return endpoint(host, port(n)?);
    }
    endpoint(host, port(control.unwrap_or("7443"))?)
}

fn mappings(args: &ArgMatches) -> Result<ArrayOfTables> {
    let mut routes = ArrayOfTables::new();
    let one = |key: &str| args.get_one::<String>(key).map(String::as_str);
    let mut add = |remote: &str, ip: &str, local: &str| -> Result<()> {
        let remote = port(remote)?;
        let mut row = Table::new();
        row["name"] = value(
            one("name")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("tcp-{remote}")),
        );
        row["type"] = value("tcp");
        row["listen"] = value(format!(":{remote}"));
        row["target"] = value(endpoint(ip, port(local)?)?);
        routes.push(row);
        Ok(())
    };
    if let Some(local) = one("local-port") {
        add(
            one("remote-port").unwrap_or(local),
            one("local-ip").unwrap_or("127.0.0.1"),
            local,
        )?;
    }
    for raw in args.get_many::<String>("map").into_iter().flatten() {
        let map = raw.strip_suffix("/tcp").unwrap_or(raw);
        ensure!(!map.contains('/'), "native quick mappings support TCP only");
        let (remote, rest) = map
            .split_once(':')
            .context("expected REMOTE:[HOST:]LOCAL")?;
        let (ip, local) = rest.rsplit_once(':').unwrap_or(("127.0.0.1", rest));
        add(remote, ip, local)?;
    }
    ensure!(
        !routes.is_empty() && (routes.len() == 1 || one("name").is_none()),
        "supply -m or -l, use -n only for one mapping"
    );
    Ok(routes)
}

fn read_key(stdin: bool) -> Result<Zeroizing<String>> {
    let key = if stdin {
        let mut line = String::new();
        use std::io::BufRead;
        io::stdin().lock().take(46).read_line(&mut line)?;
        line.truncate(line.trim_end_matches(['\r', '\n']).len());
        line
    } else {
        ensure!(
            io::stdin().is_terminal(),
            "supply --key-file or --key-stdin for noninteractive setup"
        );
        rpassword::prompt_password("Connection Key: ")?
    };
    let key = Zeroizing::new(key);
    token::validate(&key)?;
    Ok(key)
}

pub(super) async fn run(input: &[String]) -> Result<()> {
    let args = match command().try_get_matches_from(std::iter::once("rfrpc").chain(
        if input == ["help", "map"] {
            vec!["--help"]
        } else {
            input.iter().map(String::as_str).collect()
        },
    )) {
        Ok(args) => args,
        Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => {
            e.print()?;
            return Ok(());
        }
        Err(_) => bail!("invalid native arguments. Try 'rfrpc help map'"),
    };
    let routes = mappings(&args)?;
    let existing = match args.get_one::<String>("config") {
        Some(path) => Some(PathBuf::from(path)),
        None => discovery::find("rfrpc")?,
    };
    let new = existing.is_none();
    let path = existing.unwrap_or_else(|| PathBuf::from("rfrpc.toml"));
    let save = if new {
        !args.get_flag("no-save")
    } else {
        args.get_flag("save")
    };
    if new && save {
        discovery::check_directory(Path::new("."))?;
    }
    let previous = Zeroizing::new(if new {
        String::new()
    } else {
        std::fs::read_to_string(&path)?
    });
    if !new {
        ensure!(ClientConfig::load(&path)?.auth.is_some(), "quick overrides require a native token configuration");
    }
    let mut doc = if new {
        DocumentMut::new()
    } else {
        ensure!(
            path.extension().is_some_and(|s| s == "toml"),
            "quick overrides require TOML, run other formats without overrides"
        );
        previous
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("invalid client configuration"))?
    };
    let control = args.get_one::<String>("server-port").map(String::as_str);
    let target = args
        .get_one::<String>("server")
        .map(|s| address(s, control))
        .transpose()?;
    ensure!(target.is_some() || control.is_none(), "-P requires -s");
    let different = target
        .as_ref()
        .is_some_and(|s| doc.get("server").and_then(|v| v.as_str()) != Some(s.as_str()));
    if new || different {
        ensure!(
            new || !save,
            "use a separate configuration for another gateway"
        );
        doc = DocumentMut::new();
        doc["mode"] = value("native");
        doc["server"] = value(target.context("first connection requires -s SERVER")?);
        doc["client_id"] = value(format!("client-{:032x}", rand::random::<u128>()));
        doc["local_reload"] = value(save);
        doc["dynamic_services"] = value(save);
        doc["auth"] = toml_edit::Item::Table(Table::new());
        doc["auth"]["method"] = value("token");
        if let Some(file) = args.get_one::<String>("key-file") {
            doc["auth"]["token_file"] = value(
                std::fs::canonicalize(file)?
                    .to_str()
                    .context("non-UTF8 key path")?
                    .to_owned(),
            );
        } else {
            doc["auth"]["token"] = value(read_key(args.get_flag("key-stdin"))?.as_str());
        }
    } else {
        ensure!(
            !args.contains_id("key-file") && !args.get_flag("key-stdin"),
            "edit auth in your existing configuration"
        );
    }
    if !new && save && doc.contains_key("services") {
        let services = doc["services"]
            .as_array_of_tables_mut()
            .context("use [[services]] for --save")?;
        for row in routes.iter() {
            let same = services.iter().any(|existing| {
                existing.len() == row.len()
                    && row
                        .iter()
                        .all(|(k, v)| existing.get(k).and_then(|a| a.as_str()) == v.as_str())
            });
            if !same {
                services.push(row.clone());
            }
        }
    } else {
        doc["services"] = toml_edit::Item::ArrayOfTables(routes);
    }
    let text = Zeroizing::new(doc.to_string());
    let mut cfg = ClientConfig::parse(&path, &text)?;
    if !save {
        // Never reload an unrelated on-disk snapshot into a temporary session.
        cfg.dynamic_services = false;
        cfg.dynamic_plugins = false;
        cfg.dynamic_pool = false;
        cfg.local_reload = false;
    }
    ensure!(
        cfg.auth.is_some(),
        "quick startup requires a native token configuration"
    );
    let dest = path.clone();
    let callback = Box::new(move || {
        if save {
            if new {
                ensure!(
                    discovery::find("rfrpc")?.is_none(),
                    "client configuration appeared during startup"
                );
                private_file::write_new(&dest, text.as_bytes())?;
            } else {
                private_file::replace_checked(&dest, &previous, &text)?;
            }
            eprintln!("Configuration saved to {}", dest.display());
        }
        Ok(())
    });
    super::native_admin::run_ready(&path, cfg, Some(callback)).await
}

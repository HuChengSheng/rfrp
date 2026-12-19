//! Offline enrollment for the native protocol. Never reads a running gateway's configuration.
use anyhow::{bail, ensure, Context, Result};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use clap::{value_parser, Arg, ArgMatches, Command};
use mercurio_scram::StoredCredentials;
use rand::{rngs::OsRng, RngCore};
use std::{fs::OpenOptions, io::Write, path::Path};
use zeroize::Zeroizing;

mod certificates;
use crate::renewal;

fn command(program: &'static str) -> Command {
    let out = Arg::new("out")
        .long("out")
        .required(true)
        .value_name("DIR")
        .help("New private output directory in a trusted location");
    let name = Arg::new("name")
        .long("name")
        .required(true)
        .value_name("DEVICE")
        .help("Authorized device name, e.g. nas");
    let ports = Arg::new("ports")
        .long("ports")
        .required_unless_present("private-only")
        .conflicts_with("private-only")
        .num_args(1..)
        .value_parser(value_parser!(u16).range(1..))
        .value_name("PORT")
        .help("Allowed gateway ports, e.g. 6000 6001");
    let private_only = Arg::new("private-only").long("private-only").action(clap::ArgAction::SetTrue)
        .help("Issue with no public port grants. Configure [[private_services]] on the gateway");
    let cmd = Command::new(program)
        .bin_name(if program == "rfrpc" {
            "rfrpc id"
        } else {
            "rfrps id"
        })
        .about("Manage native identities offline (identity, id)")
        .subcommand_required(true)
        .arg_required_else_help(true);
    if program == "rfrpc" {
        return cmd.subcommand(
            Command::new("request")
                .visible_alias("req")
                .about("Create agent-key.pem and agent.csr. Send only the CSR to the issuer.")
                .arg(name)
                .arg(out)
                .after_help("Example: rfrpc id req --name nas --out device"),
        ).subcommand(Command::new("check")
            .about("Check a native device identity offline, optionally against one grant.toml")
            .arg(Arg::new("config").short('c').long("config").required(true).value_name("FILE"))
            .arg(Arg::new("cert").long("cert").requires("key").value_name("FILE")
                .help("Check a staged device certificate instead of tls.cert_file, requires --key"))
            .arg(Arg::new("key").long("key").requires("cert").value_name("FILE")
                .help("Private key for the staged device certificate, requires --cert"))
            .arg(Arg::new("grant").long("grant").value_name("FILE")
                .help("Check the device fingerprint, fixed ports and automatic port capacity against one grant"))
            .arg(Arg::new("issuer-ca").long("issuer-ca").value_name("FILE")
                .help("CA for checking the device chain when different from tls.ca_file"))
            .arg(Arg::new("json").long("json").short('j').action(clap::ArgAction::SetTrue))
            .after_help("Example: rfrpc id check -c agent.toml --grant issued/grant.toml -j"));
    }
    let host = Arg::new("server-name")
        .long("server-name")
        .required(true)
        .value_name("DNS_OR_IP")
        .help("Gateway hostname or literal IP verified by agents");
    let ca = Arg::new("ca")
        .long("ca")
        .required(true)
        .value_name("DIR")
        .help("Offline issuer directory containing ca.pem and ca-key.pem");
    cmd.subcommand(Command::new("init")
        .about("Create an enrollment CA and gateway TLS identity. Keep ca-key.pem offline.")
        .arg(host.clone()).arg(out.clone())
        .after_help("Example: rfrps id init --server-name gateway.example --out gateway"))
        .subcommand(Command::new("renew")
            .about("Rotate the gateway key and certificate under the existing CA, optionally only when due")
            .arg(ca.clone()).arg(host).arg(out.clone())
            .arg(Arg::new("current").long("current").value_name("CERT_FILE")
                .help("Check the current gateway certificate first. Skip issuance outside the renewal window."))
            .arg(Arg::new("renew-before-days").long("renew-before-days").requires("current")
                .value_parser(value_parser!(u32).range(0..=90)).value_name("DAYS")
                .help("Renew with at most this many days remaining (default 30 with --current)"))
            .arg(Arg::new("json").long("json").short('j').action(clap::ArgAction::SetTrue))
            .after_help("Example: rfrps id renew --ca gateway --server-name gateway.example --out next\n  rfrps id renew --ca gateway --server-name gateway.example --current active/gateway.pem --renew-before-days 30 --out next -j"))
        .subcommand(Command::new("renew-device").visible_alias("rd")
            .about("Renew a device using its original CSR and the current single-device grant")
            .arg(ca.clone()).arg(out.clone())
            .arg(Arg::new("grant").long("grant").required(true).value_name("FILE")
                .help("Current trusted single-device grant. Retain its name, public key and exact ports."))
            .arg(Arg::new("current").long("current").required(true).value_name("CERT_FILE")
                .help("Current agent.pem. Its fingerprint must match the grant."))
            .arg(Arg::new("csr").long("csr").required(true).value_name("FILE")
                .help("Original agent.csr. No device private key is needed."))
            .arg(Arg::new("renew-before-days").long("renew-before-days")
                .value_parser(value_parser!(u32).range(0..=90)).value_name("DAYS")
                .help("Renew with at most this many days remaining (default 30)"))
            .arg(Arg::new("json").long("json").short('j').action(clap::ArgAction::SetTrue))
            .after_help("rfrps id rd --ca gateway --grant issued/grant.toml --current issued/agent.pem --csr device/agent.csr --out next -j\nDeploy next/renewal.toml in place of the old grant. Run reload users for named accounts or reload grants for standalone grants.\nThe client needs auto_renew_device = true. Renewal restarts the device session."))
        .subcommand(Command::new("issue")
            .about("Sign a verified device request and write agent.pem, ca.pem and grant.toml")
            .arg(ca)
            .arg(Arg::new("user").long("user").action(clap::ArgAction::SetTrue)
                .help("Write an [auth.users.NAME] mTLS account using --name instead of a standalone [[grants]] entry"))
            .arg(Arg::new("csr").long("csr").required(true).value_name("FILE")
                .help("Device's agent.csr. Confirm its SHA-256 with the device first."))
            .arg(Arg::new("csr-sha256").long("csr-sha256").value_name("HEX")
                .help("Require this SHA-256 of the DER request obtained directly from the device"))
            .arg(name.clone()).arg(ports.clone()).arg(private_only.clone()).arg(out.clone())
            .after_help("Example: rfrps id issue --ca gateway --csr device/agent.csr --name nas --ports 6000 --out issued"))
        .subcommand(Command::new("scram")
            .about("Generate password and verifier for explicitly unencrypted native TCP")
            .arg(name).arg(ports).arg(private_only).arg(out)
            .after_help("Example: rfrps id scram --name nas --ports 6000 --out credentials"))
}

pub fn handle(program: &'static str, args: &[String]) -> Result<bool> {
    let help = args.first().is_some_and(|s| s == "help");
    let Some((topic, tail)) = args[usize::from(help)..].split_first() else {
        return Ok(false);
    };
    if !matches!(topic.as_str(), "identity" | "id") {
        return Ok(false);
    }
    let mut command = command(program);
    if tail.is_empty() {
        command.print_help()?;
        return Ok(true);
    }
    let input = std::iter::once(program)
        .chain(tail.iter().map(String::as_str))
        .chain(help.then_some("--help"));
    let parsed = match command.try_get_matches_from(input) {
        Ok(args) => args,
        Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => {
            print!("{e}");
            return Ok(true);
        }
        Err(e) => bail!("{e}"),
    };
    let (action, values) = parsed.subcommand().context("missing identity action")?;
    let field = |key: &str| {
        values
            .get_one::<String>(key)
            .expect("required CLI option")
            .as_str()
    };
    if action == "check" {
        return check_device(
            Path::new(field("config")),
            values.get_one::<String>("grant").map(Path::new),
            values.get_one::<String>("issuer-ca").map(Path::new),
            values.get_one::<String>("cert").zip(values.get_one::<String>("key")),
            values.get_flag("json"),
        ).map(|()| true);
    }
    let out = Path::new(field("out"));
    if action == "renew-device" {
        return certificates::renew_device(out, Path::new(field("ca")), Path::new(field("grant")),
            Path::new(field("current")), Path::new(field("csr")),
            values.get_one::<u32>("renew-before-days").copied().unwrap_or(30),
            values.get_flag("json")).map(|()| true);
    }
    let name = if matches!(action, "init" | "renew") {
        ""
    } else {
        let name = field("name");
        ensure!(name.len() <= 63 && crate::scram::valid_name(name)
            && name.as_bytes()[0].is_ascii_alphanumeric(),
            "expected 1-63 ASCII letters, digits, dots, hyphens or underscores starting with a letter or digit");
        name
    };
    match action {
        "init" => certificates::init(out, field("server-name"))?,
        "renew" => certificates::renew(out, Path::new(field("ca")), field("server-name"),
            values.get_one::<String>("current").map(Path::new),
            values.get_one::<u32>("renew-before-days").copied().unwrap_or(30), values.get_flag("json"))?,
        "request" => certificates::request(out, name)?,
        "issue" => certificates::issue(
            out,
            Path::new(field("ca")),
            Path::new(field("csr")),
            name,
            &ports(values),
            values.get_one::<String>("csr-sha256").map(String::as_str),
            values.get_flag("user"),
        )?,
        "scram" => scram(out, name, &ports(values))?,
        _ => bail!("unknown identity action"),
    }
    Ok(true)
}

fn check_device(config: &Path, grant: Option<&Path>, issuer: Option<&Path>,
                staged: Option<(&String, &String)>, json: bool) -> Result<()> {
    let config = crate::config::ClientConfig::load(config)?;
    ensure!(config.auth.as_ref().is_none_or(|a| a.method() == "mtls"),
            "id check requires client certificate authentication");
    let mut files = config.tls.context("identity check requires native mutual TLS")?;
    if let Some((cert, key)) = staged {
        files.cert_file = cert.into();
        files.key_file = key.into();
    }
    let certificate = crate::tls::check_device(&files, issuer)?;
    let fingerprint = hex::encode(certificate.fingerprint());
    let identity = if let Some(path) = grant {
        let device = renewal::read_grant(path)?;
        if device.account {
            ensure!(config.auth.as_ref().and_then(|auth| auth.name()) == Some(device.name.as_str()),
                "auth.name does not match the mTLS account in the grant");
        }
        ensure!(fingerprint.eq_ignore_ascii_case(&device.fingerprint), "device fingerprint differs from grant");
        let mut tcp = std::collections::HashSet::new();
        let mut udp = std::collections::HashSet::new();
        let mut requested = [0usize; 2];
        for service in &config.services {
            let Some(port) = service.port else { continue };
            let datagram = service.kind == crate::config::ServiceKind::Udp;
            if port == 0 {
                requested[usize::from(datagram)] += 1;
            } else {
                ensure!(device.ports.binary_search(&port).is_ok(), "device grant does not cover configured ports");
                if datagram { udp.insert(port); } else { tcp.insert(port); }
            }
        }
        ensure!(requested[0] + tcp.len() <= device.ports.len() && requested[1] + udp.len() <= device.ports.len(),
            "too few granted ports for the requested TCP or UDP mappings. Grant more ports or remove a service");
        Some(device.name)
    } else {
        None
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let snapshot = certificate.snapshot(now);
    if json {
        println!("{}", serde_json::json!({
            "mode": "native", "certificate": snapshot, "grant_checked": identity.is_some(),
            "grant_name": identity, "service_count": config.services.len(), "staged": staged.is_some()
        }));
    } else {
        println!("{} device certificate and key verified", if staged.is_some() { "Staged" } else { "Configured" });
        println!("Device SHA-256     {fingerprint}");
        println!("Valid until (UTC)  {} Unix seconds", snapshot["notAfterUnix"]);
        if let Some(name) = identity {
            println!("Grant              {} ({} services covered)", name.escape_debug(), config.services.len());
        }
    }
    Ok(())
}

fn ports(values: &ArgMatches) -> Vec<u16> {
    if values.get_flag("private-only") { return Vec::new(); }
    let mut ports: Vec<_> = values
        .get_many::<u16>("ports")
        .expect("required ports")
        .copied()
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

fn grant(name: &str, ports: &[u16], credential: &str) -> String {
    format!("[[grants]]\nname = \"{name}\"\n{credential}\nports = {ports:?}\n")
}

fn certificate_grant(name: &str, ports: &[u16], fingerprint: &str, account: bool) -> String {
    if account {
        let ranges = crate::token::port_ranges(ports);
        format!("[auth.users.\"{name}\"]\nmethod = \"mtls\"\nfingerprint = \"{fingerprint}\"\nallow_ports = {ranges:?}\n")
    } else {
        grant(name, ports, &format!("fingerprint = \"{fingerprint}\""))
    }
}

fn scram(out: &Path, name: &str, ports: &[u16]) -> Result<()> {
    let mut secret = Zeroizing::new([0u8; 48]);
    let mut salt = [0u8; 24];
    OsRng.try_fill_bytes(&mut *secret)?;
    OsRng.try_fill_bytes(&mut salt)?;
    let mut password = Zeroizing::new(URL_SAFE_NO_PAD.encode(&secret[..]));
    let keys = StoredCredentials::derive(&password, &salt, 65536);
    let verifier = Zeroizing::new(serde_json::json!({
        "iterations": keys.iterations, "salt": STANDARD.encode(keys.salt),
        "stored_key": STANDARD.encode(keys.stored_key), "server_key": STANDARD.encode(keys.server_key),
    }).to_string());
    password.push('\n');
    let grant = grant(name, ports, "verifier_file = \"verifier.json\"");
    publish(
        out,
        &[
            ("password.txt", &password),
            ("verifier.json", &verifier),
            ("grant.toml", &grant),
        ],
    )?;
    println!("Plaintext tunnel only. Give password.txt to the agent and verifier.json and grant.toml to the gateway.");
    Ok(())
}

// Reserve a fresh directory only after all input checks and generation succeeded.
// Publish the grant last. Never replace an existing identity, including on a retry.
fn publish(out: &Path, files: &[(&str, &str)]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(out)
            .context("create private directory (--out must be new)")?;
    }
    #[cfg(windows)]
    crate::windows::private_dir(out).context("create private directory (--out must be new)")?;
    #[cfg(not(any(windows, unix)))]
    bail!("private output directories require Unix or Windows");
    for (name, data) in files {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(out.join(name))
            .with_context(|| format!("create {name}"))?;
        file.write_all(data.as_bytes())?;
        file.sync_all()?;
    }
    Ok(())
}

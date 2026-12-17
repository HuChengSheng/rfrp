//! Offline migration of a rendered legacy configuration. Keep the emitted
//! document independent of the caller's terminal and of subsequent edits.
use super::{includes, legacy, schema, template, Role, UpstreamCheck};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{fs, io::Read, path::Path};

fn help(program: &str) {
    println!("Preview legacy INI migration to frp JSON (alias: mig).

Usage:
  {program} migrate --mode frp -c <FILE> [-o <NEW.json> | --check <FILE.json>] [-u] [--deny-unmapped]
  {program} mig -c <launch.toml> [--dry-run]

  -c, --config <FILE>   Raw INI with --mode frp, or an frp launch file
  -o, --output <FILE>   Create a private JSON file. Existing paths are refused.
  -u, --upstream        Also require frp v0.72.0 fields in the output
      --deny-unmapped   Fail on unused INI keys, including inactive routes
      --check <FILE>    Compare a saved JSON snapshot with current rendered INI
                        without writing files or evaluating the saved JSON
      --dry-run         Preview only (default without -o)
  -h, --help            Show this help

Includes, ranges and templates become a snapshot with credentials.
Keys consumed by interpolation are counted separately from unused keys.
Keep the same working directory for relative paths. Review with verify
before switching. The original files are never overwritten.");
}

// Compare the parsed data, never execute a second template. Reject ambiguous
// duplicate members and report fixed categories only, even for user map keys.
fn compare(path: &Path, expected: &Value) -> Result<()> {
    const MAX_BYTES: u64 = 64 * 1024 * 1024;
    ensure!(path.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("json")),
            "--check requires a .json file");
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(path).context("opening saved migration snapshot")?;
    let meta = file.metadata().context("checking saved migration snapshot")?;
    ensure!(meta.is_file() && meta.len() <= MAX_BYTES, "expected a regular JSON file up to 64 MiB");
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).context("reading saved migration snapshot")?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "saved migration snapshot exceeds 64 MiB");
    ensure!(!bytes.windows(2).any(|w| w == b"{{"), "saved JSON contains raw template delimiters");
    let saved = rfrp_json::parse(&bytes).context("checking saved migration JSON")?;
    let saved = saved.as_object().context("expected a migration JSON object")?;
    let expected = expected.as_object().context("expected a rendered JSON object")?;
    let mut differences = std::collections::BTreeSet::new();
    for key in saved.keys().chain(expected.keys()) {
        if saved.get(key) == expected.get(key) { continue; }
        differences.insert(match key.as_str() {
            "auth" => "authentication",
            "transport" => "transport",
            "webServer" => "management",
            "allowPorts" | "maxPortsPerClient" => "port policy",
            "httpPlugins" => "server plugins",
            "start" => "selection",
            "proxies" => "proxies",
            "visitors" => "visitors",
            _ => "other settings",
        });
    }
    ensure!(differences.is_empty(), "saved migration snapshot differs in {}",
            differences.into_iter().collect::<Vec<_>>().join(", "));
    println!("Saved JSON matches the current migration snapshot.");
    Ok(())
}

pub fn handle<T: DeserializeOwned>(
    program: &str, role: Role, args: &[String],
    validate: impl FnOnce(T, &Path) -> Result<()>,
    publish: impl FnOnce(&Path, &[u8]) -> Result<()>,
) -> Result<bool> {
    let verb = |arg: &str| matches!(arg, "migrate" | "mig");
    if matches!(args, [cmd, topic] if cmd == "help" && verb(topic)) {
        help(program);
        return Ok(true);
    }
    let mut index = 0;
    while let Some(key) = args.get(index) {
        match key.as_str() {
            "--mode" | "-c" | "--config" => index += 2,
            cmd if verb(cmd) => break,
            _ => return Ok(false),
        }
    }
    if index >= args.len() { return Ok(false); }
    let mut options = args[..index].iter().chain(args[index+1..].iter());
    let (mut source, mut output, mut mode) = (None, None, None);
    let (mut check_file, mut deny_unmapped) = (None, false);
    let (mut preview, mut upstream) = (false, false);
    while let Some(arg) = options.next() {
        let slot = match arg.as_str() {
            "-h" | "--help" => { help(program); return Ok(true); }
            "--dry-run" if !preview => { preview = true; continue; }
            "--deny-unmapped" if !deny_unmapped => { deny_unmapped = true; continue; }
            "--check" => &mut check_file,
            "-u" | "--upstream" if !upstream => { upstream = true; continue; }
            "-c" | "--config" => &mut source,
            "--mode" => &mut mode,
            "-o" | "--output" => &mut output,
            _ => bail!("unknown or repeated option. Try '{program} help migrate'"),
        };
        ensure!(slot.is_none(), "duplicate migration option {arg}");
        *slot = Some(options.next().filter(|v| !v.is_empty() && !v.starts_with('-'))
            .with_context(|| format!("missing value for {arg}"))?.as_str());
    }
    ensure!(!preview || output.is_none(), "--dry-run cannot be combined with --output");
    ensure!(check_file.is_none() || output.is_none(), "--check cannot be combined with --output");
    let path = Path::new(source.context("migrate requires -c <FILE>")?);
    let crate::Selection::Frp(path) = crate::select(mode, path)? else {
        bail!("migrate requires frp mode");
    };
    let input = fs::read_to_string(&path).context("reading migration input")?;
    ensure!(legacy::detected(&input), "expected legacy INI with [common]");
    let rendered = template::render(input, &path, true)?;
    let mut snapshot = legacy::Snapshot::default();
    let mut document = legacy::parse_config(&rendered, role, None, Some(&mut snapshot))
        .map_err(|_| anyhow!("cannot convert legacy INI. Check role, fields and include files"))?;
    if snapshot.unmapped > 0 {
        eprintln!("Warning: {} unmapped INI keys. Review {}",
                  snapshot.unmapped, snapshot.locations.join(", "));
        ensure!(!deny_unmapped, "unmapped INI keys rejected by --deny-unmapped");
    }
    // Pin the Rust gateway's default so the generated file cannot quietly
    // enable plaintext or broaden a management bind on another gateway.
    if role == Role::Server && document["transport"]["tls"]["force"].is_null() {
        document["transport"]["tls"]["force"] = true.into();
    }
    if document["webServer"]["port"].as_u64().is_some_and(|p| p > 0)
        && document["webServer"]["addr"].is_null() {
        document["webServer"]["addr"] = "127.0.0.1".into();
    }
    schema::normalize(&mut document, role, true)
        .map_err(|_| anyhow!("legacy fields are incompatible with the modern frp schema"))?;
    if upstream {
        let mut check = UpstreamCheck::default();
        check.document(&document, role, false);
        check.finish(true)?;
    }
    // JSON is rendered by both programs *before* parsing. Escape opening
    // braces in all JSON strings to make rendered data inert on reload.
    let mut encoded = serde_json::to_string_pretty(&document)?.replace("{{", r"\u007b\u007b");
    encoded.push('\n');
    let parsed = serde_json::from_str(&encoded).map_err(|_| anyhow!("invalid migrated configuration"))?;
    validate(parsed, &path).map_err(|_| anyhow!("invalid migrated configuration or local resources. Check the source with verify"))?;
    let count = |key: &str| document[key].as_array().map_or(0, Vec::len);
    println!("frp JSON    proxies={} visitors={} inactive={} plugins={} includes={} variables={} unmapped={}",
        count("proxies"), count("visitors"), snapshot.inactive, count("httpPlugins"), snapshot.includes,
        snapshot.variables, snapshot.unmapped);
    println!("Rendered snapshot includes credentials. Keep the original working directory.");
    if let Some(file) = check_file {
        compare(Path::new(file), &document)?;
    } else if let Some(destination) = output {
        let destination = Path::new(destination);
        ensure!(destination.extension().and_then(|e| e.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("json")),
                "migration output must be a new .json file");
        for pattern in snapshot.patterns {
            ensure!(!includes::covers(&pattern, destination)?, "output would match the source INI includes");
        }
        publish(destination, encoded.as_bytes())?;
        println!("Created new JSON configuration. Verify it before switching.");
    } else {
        println!("Preview only. Use -o <NEW.json> to write the configuration.");
    }
    Ok(true)
}

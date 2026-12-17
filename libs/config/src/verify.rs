//! Offline configuration checks shared by the two command-line programs.
use super::{select, Selection};
use super::compat::UpstreamCheck;
use anyhow::{bail, ensure, Context, Result};
use std::path::Path;

fn help(program: &str) {
    println!(
        "Check a configuration and its local credentials before starting {program}.\n\n\
         Usage:\n  {program} verify -c <FILE> [--mode native|frp] [-u]\n\n\
         Options:\n  -c, --config <FILE>    Native configuration or rfrp launch file\n      \
         --mode frp         Read an original frp TOML, JSON, YAML or legacy INI file\n  \
         -u, --upstream         Check fields against frp v0.72.0 before rollback (frp mode only)\n                         Includes disabled routes and Store entries. No files are changed.\n  \
         --strict_config[=true|false]     Reject unknown modern frp config fields (default true)\n  \
         --allow-unsafe=TokenSourceExec   Validate the helper configuration without executing it\n  \
         -h, --help             Show this help\n\n\
         Examples:\n  {program} verify -c config.toml\n  {program} --mode frp verify -c upstream.toml\n\n\
         Exit status: 0 on success, 1 on error. No listener or network access is needed."
    );
    if program == "rfrpc" {
        println!("\nLegacy INI: migrate http2http and tls2raw to TOML, JSON or YAML before switching to frpc v0.72.0.");
        println!("\nDirectory check:\n  rfrpc verify --mode frp --config-dir <DIR>\n  Recursively check every client file (--config_dir is also accepted). An explicit -c selects one file for verify.");
    }
}

/// Recognize verify as a subcommand even when global config flags precede it.
/// A config file literally named "verify" is still an argument to -c.
pub fn handle(
    program: &str,
    args: &[String],
    validate: impl Fn(&Selection) -> Result<()>,
) -> Result<bool> {
    handle_checked(program, args, |selection, check| {
        ensure!(check.is_none(), "this caller does not support --upstream");
        validate(selection)
    })
}

pub fn handle_checked(
    program: &str,
    args: &[String],
    validate: impl Fn(&Selection, Option<&mut UpstreamCheck>) -> Result<()>,
) -> Result<bool> {
    if args.first().is_some_and(|s| s == "help") && args.get(1).is_some_and(|s| s == "verify") {
        ensure!(
            args.len() == 2,
            "unexpected help topic. Try '{program} help verify'"
        );
        help(program);
        return Ok(true);
    }
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "-c" | "--config" | "--mode" => index += 2,
            "--config-dir" if program == "rfrpc" => index += 2,
            "verify" => break,
            _ => return Ok(false),
        }
    }
    if index >= args.len() {
        return Ok(false);
    }
    let (before, rest) = args.split_at(index);
    if rest[1..]
        .iter()
        .any(|s| matches!(s.as_str(), "-h" | "--help"))
    {
        help(program);
        return Ok(true);
    }
    let (mut path, mut mode, mut directory) = (None, None, None);
    let mut upstream = false;
    let mut options = before.iter().chain(&rest[1..]);
    while let Some(key) = options.next() {
        let field = match key.as_str() {
            "-u" | "--upstream" => {
                ensure!(!upstream, "duplicate --upstream");
                upstream = true;
                continue;
            }
            "-c" | "--config" => &mut path,
            "--mode" => &mut mode,
            "--config-dir" if program == "rfrpc" => &mut directory,
            _ => bail!("unexpected verify option. Try '{program} help verify'"),
        };
        ensure!(field.is_none(), "duplicate verify option {key}");
        *field = Some(
            options
                .next()
                .filter(|s| !s.starts_with('-'))
                .with_context(|| format!("missing value for {key}"))?
                .as_str(),
        );
    }
    if let Some(file) = path {
        check_file(program, mode, Path::new(file), upstream, &validate)?;
    } else if let Some(dir) = directory.filter(|s| !s.is_empty()) {
        let scan = super::directory::scan(Path::new(dir))?;
        let mut errors = scan.errors;
        for file in &scan.files {
            if let Err(err) = check_file(program, mode, file, upstream, &validate) {
                eprintln!("{err:#}");
                errors += 1;
            }
        }
        ensure!(errors == 0, "{errors} configuration directory errors");
        println!("checked {} client files in {}", scan.files.len(), dir);
    } else {
        bail!("verify requires -c <FILE>");
    }
    Ok(true)
}

fn check_file(program: &str, mode: Option<&str>, file: &Path, upstream: bool,
              validate: &impl Fn(&Selection, Option<&mut UpstreamCheck>) -> Result<()>) -> Result<()> {
    let selection = select(mode, file).with_context(|| format!("loading {}", file.display()))?;
    let (model, effective_file) = match &selection {
        Selection::Native(path) => ("native", path),
        Selection::Frp(path) => ("frp", path),
    };
    ensure!(!upstream || matches!(selection, Selection::Frp(_)), "--upstream requires frp mode");
    let mut audit = upstream.then(UpstreamCheck::default);
    let result = validate(&selection, audit.as_mut());
    if let Some(audit) = audit {
        audit.finish(result.is_ok()).with_context(|| format!("checking upstream fields in {}", effective_file.display()))?;
    }
    result.with_context(|| {
        format!(
            "checking {model} configuration {}",
            effective_file.display()
        )
    })?;
    println!("{program}: {} ({model}) is valid", effective_file.display());
    Ok(())
}

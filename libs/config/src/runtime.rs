//! Standalone process scheduling. Embedded applications keep their own runtime.
use anyhow::{ensure, Context, Result};
use tokio::runtime::{Builder, Runtime};

const LIMIT: usize = 64;

fn count(value: &str) -> Result<usize> {
    if value == "auto" {
        return Ok(std::thread::available_parallelism()
            .context("detecting CPU parallelism for --workers")?
            .get()
            .min(LIMIT));
    }
    value
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| value.parse::<usize>().ok())
        .flatten()
        .filter(|n| (1..=LIMIT).contains(n))
        .context("--workers requires auto or an integer from 1 to 64")
}

/// Read only global startup options. Stop at the command boundary so that
/// option-like filenames, credentials and query arguments remain opaque.
fn extract(args: &mut Vec<String>) -> Result<Option<usize>> {
    let mut workers = None;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--workers" => {
                ensure!(workers.is_none(), "duplicate --workers");
                workers = Some(count(args.get(i + 1).context("missing --workers value")?)?);
                args.drain(i..i + 2);
            }
            flag if flag.starts_with("--workers=") => {
                ensure!(workers.is_none(), "duplicate --workers");
                workers = Some(count(&flag["--workers=".len()..])?);
                args.remove(i);
            }
            "-c" | "--config" | "--config-dir" | "--config_dir" | "--mode" | "--admin-socket"
            | "--allow-unsafe" | "--allow_unsafe" => i += 2,
            "--strict_config" | "--strict-config" => i += 1,
            flag if flag.starts_with("--") && flag.contains('=') => i += 1,
            _ => break,
        }
    }
    if workers.is_some() {
        ensure!(i == args.len() || args.get(i).is_some_and(|s| matches!(s.as_str(),
            "tcp" | "udp" | "http" | "https" | "tcpmux" | "stcp" | "sudp" | "xtcp" | "--help" | "-h")),
            "--workers is a startup option");
    }
    Ok(workers)
}

pub fn standalone(args: &mut Vec<String>) -> Result<Runtime> {
    let workers = extract(args)?.unwrap_or(1);
    let mut builder = if workers == 1 {
        Builder::new_current_thread()
    } else {
        let mut builder = Builder::new_multi_thread();
        builder.worker_threads(workers);
        builder
    };
    Ok(builder.enable_all().build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(Option<usize>, Vec<String>)> {
        let mut args = args.iter().map(|s| s.to_string()).collect();
        Ok((extract(&mut args)?, args))
    }

    #[test]
    fn startup_preserves_option_values_and_subcommand_arguments() {
        let (n, rest) = parse(&["-c", "--workers=5", "--mode", "frp", "--workers", "3"]).unwrap();
        assert_eq!(n, Some(3));
        assert_eq!(rest, ["-c", "--workers=5", "--mode", "frp"]);
        let (n, rest) = parse(&["--workers=2", "--mode", "frp", "tcp", "--token", "--workers=8"]).unwrap();
        assert_eq!(n, Some(2));
        assert_eq!(rest, ["--mode", "frp", "tcp", "--token", "--workers=8"]);
        let (n, rest) = parse(&["conn", "--proxy", "--workers=7"]).unwrap();
        assert_eq!(n, None);
        assert_eq!(rest, ["conn", "--proxy", "--workers=7"]);
    }

    #[test]
    fn bounded_worker_counts() {
        assert_eq!(count("1").unwrap(), 1);
        assert_eq!(count("64").unwrap(), LIMIT);
        assert!((1..=LIMIT).contains(&count("auto").unwrap()));
        for v in ["", "-1", "0", "+2", " 1", "65", "1.2", "AUTO", "18446744073709551616"] {
            assert!(count(v).is_err());
        }
        for bad in [&["--workers"][..], &["--workers=2", "--workers", "2"], &["--workers=2", "status"]] {
            assert!(parse(bad).is_err());
        }
    }
}

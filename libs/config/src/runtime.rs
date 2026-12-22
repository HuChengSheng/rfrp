//! Standalone process scheduling. Embedded applications keep their own runtime.
use anyhow::{ensure, Context, Result};
use std::{io, num::NonZeroUsize};
use tokio::runtime::{Builder, Runtime};

fn count(value: &str) -> Result<usize> {
    value
        .bytes()
        .all(|c| c.is_ascii_digit())
        .then(|| value.parse::<usize>().ok())
        .flatten()
        .filter(|&n| n > 0)
        .context("--workers requires auto or a positive integer")
}

fn effective_workers(requested: Option<usize>, detected: io::Result<NonZeroUsize>) -> usize {
    let available = detected.as_ref().map_or(1, |n| n.get());
    let requested = requested.unwrap_or(available);
    if let Err(error) = detected {
        if requested > 1 {
            eprintln!("Warning: could not detect available CPUs ({error}). --workers requested {requested}, using 1. Use --workers auto to follow the available CPUs.");
        } else {
            eprintln!("Warning: could not detect available CPUs ({error}). Falling back to 1 Tokio worker.");
        }
        return 1;
    }
    let workers = requested.min(available.saturating_mul(2));
    if workers < requested {
        eprintln!("Warning: --workers requested {requested}, using {workers} (twice the {available} available CPUs). Use --workers auto to match the available CPUs.");
    }
    workers
}

#[derive(Default)]
struct Options {
    workers: Option<usize>,
    codec_capacity: Option<i64>,
}

/// Read only global startup options. Stop at the command boundary so that
/// option-like filenames, credentials and query arguments remain opaque.
fn extract(args: &mut Vec<String>) -> Result<Options> {
    let mut options = Options::default();
    let mut saw_workers = false;
    let mut saw_codec = false;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if matches!(flag, "--workers" | "--codec-capacity") {
            let value = inline.or_else(|| args.get(i + 1).map(String::as_str))
                .with_context(|| format!("missing {flag} value"))?;
            if flag == "--workers" {
                ensure!(!saw_workers, "duplicate --workers");
                saw_workers = true;
                if value != "auto" {
                    options.workers = Some(count(value)?);
                }
            } else {
                ensure!(!saw_codec, "duplicate --codec-capacity");
                saw_codec = true;
                if value != "auto" {
                    options.codec_capacity = Some(value.parse().context("--codec-capacity requires auto or an integer")?);
                }
            }
            let consumed = if inline.is_some() { 1 } else { 2 };
            args.drain(i..i + consumed);
            continue;
        }
        match arg.as_str() {
            "-c" | "--config" | "--config-dir" | "--config_dir" | "--mode" | "--admin-socket"
            | "--allow-unsafe" | "--allow_unsafe" | "-s" | "--server" | "-P" | "--server-port"
            | "-m" | "--map" | "-l" | "--local-port" | "-r" | "--remote-port" | "-i" | "--local-ip"
            | "-n" | "--name" | "-p" | "--protocol" | "--user" | "--key-file" => i += 2,
            "--strict_config" | "--strict-config" | "--no-web" | "--key-stdin" | "--save" | "--no-save" => i += 1,
            flag if flag.starts_with("--") && flag.contains('=') => i += 1,
            _ => break,
        }
    }
    if saw_workers || saw_codec {
        ensure!(i >= args.len() || args.get(i).is_some_and(|s| matches!(s.as_str(),
            "tcp" | "udp" | "http" | "https" | "tcpmux" | "stcp" | "sudp" | "xtcp" | "--help" | "-h")),
            "{} is a startup option", if saw_codec { "--codec-capacity" } else { "--workers" });
    }
    Ok(options)
}

// Growing Linux's shared file table may wait for an RCU grace period on
// the thread accepting or dialing a connection. Grow it once before Tokio
// starts any threads. The temporary duplicate never changes RLIMIT_NOFILE.
#[cfg(target_os = "linux")]
fn prepare_fd_table() {
    use rustix::process::{getrlimit, Resource};

    let slots = getrlimit(Resource::Nofile).current.unwrap_or(1024).min(1024);
    if slots > 64 {
        // Best effort. Missing stderr or a restricted sandbox is harmless.
        drop(rustix::io::fcntl_dupfd_cloexec(std::io::stderr(), slots as i32 - 1));
    }
}

pub fn standalone(args: &mut Vec<String>) -> Result<(Runtime, Option<i64>)> {
    let (runtime, capacity, _) = standalone_with_policy(args)?;
    Ok((runtime, capacity))
}

/// Return the parsed worker policy so a standalone client can respect an
/// explicit thread count without inspecting unparsed command arguments.
pub fn standalone_with_policy(args: &mut Vec<String>) -> Result<(Runtime, Option<i64>, bool)> {
    let options = extract(args)?;
    let workers = effective_workers(options.workers, std::thread::available_parallelism());
    #[cfg(target_os = "linux")]
    prepare_fd_table();
    let mut builder = if workers == 1 {
        Builder::new_current_thread()
    } else {
        let mut builder = Builder::new_multi_thread();
        builder.worker_threads(workers);
        builder
    };
    Ok((builder.enable_all().build()?, options.codec_capacity, options.workers.is_none()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(Option<usize>, Vec<String>)> {
        let mut args = args.iter().map(|s| s.to_string()).collect();
        Ok((extract(&mut args)?.workers, args))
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
    fn codec_capacity_is_a_process_option_in_either_order() {
        for input in [
            "--codec-capacity=21 --workers 3 --config-dir clients",
            "--workers=3 --config-dir clients --codec-capacity 21",
        ] {
            let mut args = input.split_whitespace().map(str::to_owned).collect();
            let options = extract(&mut args).unwrap();
            assert_eq!(options.workers, Some(3));
            assert_eq!(options.codec_capacity, Some(21));
            assert_eq!(args, ["--config-dir", "clients"]);
        }
        let mut args = vec!["--codec-capacity=auto".to_owned()];
        assert_eq!(extract(&mut args).unwrap().codec_capacity, None);
        assert!(args.is_empty());
        for input in ["--codec-capacity", "--codec-capacity=", "--codec-capacity xyz",
            "--codec-capacity=auto --codec-capacity 3", "--codec-capacity=4 info",
            "--workers=auto --workers=2"] {
            assert!(extract(&mut input.split_whitespace().map(str::to_owned).collect()).is_err());
        }
        for input in ["-c --codec-capacity=9", "--key-file --codec-capacity=9", "tcp --token --codec-capacity=9"] {
            let mut args: Vec<_> = input.split_whitespace().map(str::to_owned).collect();
            assert_eq!(extract(&mut args).unwrap().codec_capacity, None);
            assert_eq!(args.join(" "), input);
        }
    }

    #[test]
    fn worker_counts_follow_the_cpu_budget_without_a_fixed_ceiling() {
        let select = |requested: &str, cpus| {
            let mut args = vec![format!("--workers={requested}")];
            effective_workers(extract(&mut args).unwrap().workers, Ok(NonZeroUsize::new(cpus).unwrap()))
        };
        assert_eq!(select("auto", 96), 96);
        assert_eq!(select("129", 96), 129);
        assert_eq!(select("5", 2), 4);
        assert_eq!(select(&usize::MAX.to_string(), 1), 2);
        for v in ["", "-1", "0", "+2", " 1", "1.2", "AUTO", "18446744073709551616"] {
            assert!(count(v).is_err());
        }
        for bad in [&["--workers"][..], &["--workers=2", "--workers", "2"], &["--workers=2", "status"]] {
            assert!(parse(bad).is_err());
        }
    }

    #[test]
    fn unavailable_cpu_count_falls_back_to_one_worker() {
        for mut args in [vec![], vec!["--workers=auto".to_owned()], vec!["--workers=129".to_owned()]] {
            let error = io::Error::new(io::ErrorKind::PermissionDenied, "CPU detection denied");
            assert_eq!(effective_workers(extract(&mut args).unwrap().workers, Err(error)), 1);
            assert!(args.is_empty());
        }
    }

    #[test]
    fn default_and_auto_follow_the_cpu_budget_and_allow_an_explicit_count() {
        let detected = std::thread::available_parallelism();
        let available = detected.as_ref().map_or(1, |n| n.get());
        for (mut args, expected) in [
            (vec![], available),
            (vec!["--workers=auto".to_owned()], available),
            (vec!["--workers".to_owned(), "1".to_owned()], 1),
            (vec!["--workers=2".to_owned()], if detected.is_ok() { 2 } else { 1 }),
        ] {
            let automatic = args.is_empty() || args[0] == "--workers=auto";
            let (runtime, capacity, auto) = standalone_with_policy(&mut args).unwrap();
            assert_eq!(auto, automatic);
            assert_eq!(capacity, None);
            assert_eq!(runtime.metrics().num_workers(), expected);
            assert!(args.is_empty());
        }
    }
}

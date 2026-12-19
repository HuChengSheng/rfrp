//! Explicit configuration always wins. No discovery for help or management commands.
use anyhow::{ensure, Context, Result};
use rfrp_config::discovery;
use rfrp_native::{config::ServerConfig, private_file, token, web_auth};
use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub(super) struct FirstRun {
    config: Zeroizing<String>,
    display: Zeroizing<String>,
    web: bool,
}

fn terminal() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
        && !Path::new("/.dockerenv").exists()
        && std::env::var_os("RFRP_NONINTERACTIVE").is_none()
}

fn save_credentials(path: &Path, text: &str) -> Result<()> {
    private_file::write_new(path, text.as_bytes())
        .context("cannot save credentials, check directory permissions and existing credentials file")
}

impl FirstRun {
    fn new(web: bool) -> Result<Self> {
        discovery::check_directory(Path::new("."))?;
        let key = token::generate()?;
        let mut config = Zeroizing::new(format!(
            "mode = \"native\"\nlisten = \"0.0.0.0:7443\"\nproxy_bind = \"0.0.0.0\"\n\n[auth]\nmethod = \"token\"\ntoken = \"{}\"\nallow_ports = [\"1024-65535\"]\n", *key));
        let mut display = Zeroizing::new(format!("Connection Key  {}\n", *key));
        if web {
            use std::fmt::Write;
            let password = token::generate()?;
            let hash = web_auth::hash_password(&password)?;
            writeln!(&mut *config, "\n[web]\nenabled = true\nlisten = \"127.0.0.1:7500\"\nuser = \"admin\"\npassword_hash = \"{hash}\"")?;
            writeln!(
                &mut *display,
                "Username        admin\nPassword        {}",
                *password
            )?;
        }
        Ok(Self {
            config,
            display,
            web,
        })
    }

    pub(super) fn parse(&self, path: &Path) -> Result<ServerConfig> {
        ServerConfig::parse(path, &self.config)
    }

    pub(super) fn publish(self, path: &Path) -> Result<()> {
        ensure!(
            discovery::find("rfrps")?.is_none(),
            "configuration appeared during startup"
        );
        let interactive = terminal();
        if !interactive {
            save_credentials(Path::new(".rfrps-bootstrap"), &self.display)?;
            eprintln!("Private credentials saved to .rfrps-bootstrap beside the configuration. Remove after secure collection.");
        }
        private_file::write_new(path, self.config.as_bytes())?;
        if interactive {
            eprint!("{}", *self.display);
        }
        if self.web {
            eprintln!("Dashboard       http://127.0.0.1:7500/");
        }
        eprintln!(
            "Created {}. Public TCP and UDP mappings listen on all IPv4 interfaces.",
            path.display()
        );
        Ok(())
    }
}

pub(super) fn startup(args: &mut Vec<String>) -> Result<Option<FirstRun>> {
    let no_web = args.as_slice() == ["--no-web"];
    if !args.is_empty() && !no_web {
        return Ok(None);
    }
    let existing = discovery::find("rfrps")?;
    ensure!(
        !no_web || existing.is_none(),
        "--no-web is for initialization only, edit [web] in your configuration"
    );
    let first = if existing.is_none() {
        Some(FirstRun::new(!no_web)?)
    } else {
        None
    };
    let path = existing.unwrap_or_else(|| PathBuf::from("rfrps.toml"));
    *args = vec!["-c".into(), path.display().to_string()];
    Ok(first)
}

pub(super) fn reset(args: &[String]) -> Result<()> {
    let path = match args {
        [] => discovery::find("rfrps")?.context("no gateway configuration")?,
        [flag, file] if flag == "-c" => PathBuf::from(file),
        _ => anyhow::bail!("usage: rfrps admin reset [-c rfrps.toml]"),
    };
    ensure!(
        path.extension().is_some_and(|e| e == "toml"),
        "reset requires a TOML configuration"
    );
    let previous = Zeroizing::new(discovery::read(&path)?);
    let cfg = ServerConfig::parse(&path, &previous)?;
    ensure!(
        cfg.web.is_some_and(|web| web.password_hash.is_some()),
        "no hashed dashboard credentials"
    );
    let mut doc = previous
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid configuration"))?;
    let password = token::generate()?;
    doc["web"]["password_hash"] = toml_edit::value(web_auth::hash_password(&password)?);
    let display = Zeroizing::new(format!("New password    {}\n", *password));
    let interactive = terminal();
    if !interactive {
        save_credentials(&path.with_file_name(".rfrps-admin-reset"), &display)?;
        eprintln!("New password saved to .rfrps-admin-reset beside the configuration. Remove after secure collection.");
    }
    private_file::replace_checked(&path, &previous, &doc.to_string())?;
    if interactive {
        eprint!("{}", *display);
    }
    eprintln!("Administrator password updated on disk. Restart the gateway to apply it.");
    Ok(())
}

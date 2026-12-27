//! Parse the frp v0 SSH exec payload as data only. No shell expansion.
use anyhow::{bail, ensure, Context, Result};
use rfrp_config::compat::{flag_list, flag_pairs, go_integer};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) struct Command {
    pub user: String,
    pub client: String,
    pub proxy: Value,
}

pub(super) const HELP: &str = "frp (via SSH)\n\
Usage: ssh -R :80:HOST:PORT v0@GATEWAY TYPE [OPTIONS]\n\
  --proxy_name NAME (-n)  --user USER (-u)  --client-id ID\n\
  Authenticate with a public key or enter the token at the SSH password prompt.\n\
  --metadatas key=value  --annotations key=value\n\
  Repeat list options to append entries. Each map key must be unique.\n\
  tcp      --remote_port PORT (-r)\n\
  http     --custom_domain HOST (-d)  --sd SUBDOMAIN  --locations PATH\n\
           --http_user USER  --http_pwd PASSWORD  --host_header_rewrite HOST\n\
  https    --custom_domain HOST (-d)  --sd SUBDOMAIN\n\
  tcpmux   --mux httpconnect  --custom_domain HOST (-d)  --sd SUBDOMAIN\n\
           --http_user USER  --http_pwd PASSWORD\n\
  stcp     --sk SECRET  --allow_users USER1,USER2\n";

pub(super) fn parse(input: &str, assigned: Option<&str>) -> Result<Option<Command>> {
    ensure!(
        input.len() <= 10_240 && input.chars().all(super::super::printable),
        "invalid SSH declaration"
    );
    let mut args = input.split_ascii_whitespace();
    let kind = args.next().context("missing proxy type")?;
    if matches!(kind, "help" | "--help" | "-h") {
        return Ok(None);
    }
    ensure!(
        matches!(kind, "tcp" | "http" | "https" | "tcpmux" | "stcp"),
        "unsupported proxy type"
    );
    let mut values = BTreeMap::new();
    let mut lists = BTreeMap::<&str, Vec<String>>::new();
    let mut maps = BTreeMap::<&str, BTreeMap<String, String>>::new();
    let domain = matches!(kind, "http" | "https" | "tcpmux");
    while let Some(flag) = args.next() {
        if matches!(flag, "--help" | "-h") {
            return Ok(None);
        }
        let (name, inline) = if let Some(long) = flag.strip_prefix("--") {
            let (key, value) = long
                .split_once('=')
                .map_or((long, None), |(k, v)| (k, Some(v)));
            (key.replace('-', "_"), value)
        } else {
            let short = flag.strip_prefix('-').context("invalid SSH flag")?;
            let (key, rest) = short
                .split_at_checked(1)
                .context("invalid short SSH flag")?;
            let name = match key {
                "n" => "proxy_name",
                "u" => "user",
                "r" => "remote_port",
                "d" => "custom_domain",
                _ => bail!("unsupported short SSH option"),
            };
            let value = (!rest.is_empty()).then(|| rest.strip_prefix('=').unwrap_or(rest));
            (name.to_owned(), value)
        };
        let value = inline
            .or_else(|| args.next())
            .context("missing flag value")?;
        match name.as_str() {
            "custom_domain" if domain => lists
                .entry("custom_domains")
                .or_default()
                .extend(flag_list(value)?),
            "locations" if kind == "http" => lists
                .entry("locations")
                .or_default()
                .extend(flag_list(value)?),
            "allow_users" if kind == "stcp" => lists
                .entry("allow_users")
                .or_default()
                .extend(flag_list(value)?),
            "metadatas" | "annotations" => {
                let field = if name == "metadatas" {
                    "metas"
                } else {
                    "annotations"
                };
                let map = maps.entry(field).or_default();
                for item in flag_pairs(value)? {
                    let (key, entry) = item
                        .split_once('=')
                        .context("invalid SSH key=value option")?;
                    ensure!(
                        !key.is_empty() && map.insert(key.to_owned(), entry.to_owned()).is_none(),
                        "invalid or duplicate SSH map key"
                    );
                }
            }
            _ => ensure!(values.insert(name, value).is_none(), "duplicate SSH flag"),
        }
    }
    let requested = values.remove("user").unwrap_or_default();
    let user = assigned
        .filter(|s| !s.is_empty())
        .unwrap_or(requested)
        .to_owned();
    let client = values.remove("client_id").unwrap_or_default().to_owned();
    ensure!(
        user.len() <= 128 && client.len() <= 128,
        "identity too long"
    );
    let name = values
        .remove("proxy_name")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("sshtunnel-{kind}-{:08x}", rand::random::<u32>()));
    let name = if user.is_empty() {
        name
    } else {
        format!("{user}.{name}")
    };
    let mut proxy = json!({"proxy_name":name, "proxy_type":kind});
    for (field, items) in lists {
        proxy[field] = json!(items);
    }
    for (field, items) in maps {
        proxy[field] = json!(items);
    }
    for (field, value) in values {
        match field.as_str() {
            "remote_port" if kind == "tcp" => {
                proxy["remote_port"] = json!(u16::try_from(go_integer(value)?)?)
            }
            "sd" if domain => proxy["subdomain"] = json!(value),
            "host_header_rewrite" if kind == "http" => proxy[field] = json!(value),
            "http_user" | "http_pwd" if matches!(kind, "http" | "tcpmux") => {
                proxy[field] = json!(value)
            }
            "mux" if kind == "tcpmux" => proxy["multiplexer"] = json!(value),
            "sk" if kind == "stcp" => proxy["sk"] = json!(value),
            _ => bail!("unsupported SSH option"),
        }
    }
    Ok(Some(Command {
        user,
        client,
        proxy,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_declarations_never_take_login_credentials() {
        for option in ["-t demo", "-tdemo", "--token demo", "--token=demo"] {
            let declaration = format!("tcp -r 6000 {option}");
            assert!(parse(&declaration, None).is_err());
            assert!(parse(&declaration, Some("team")).is_err());
        }
        let cmd = parse("tcp -n web -r 6000 -u other", Some("team"))
            .unwrap()
            .unwrap();
        assert_eq!(cmd.proxy["proxy_name"], "team.web");
    }
}

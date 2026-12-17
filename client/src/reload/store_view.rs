//! Only the saved route identity and enable flag may reach CLI output.
use anyhow::{bail, Context, Result};
use rfrp_management::{Client, RouteSource, StoreKind};
use serde::Serialize;
use serde_json::Value;

pub(super) const HELP: &str = "Inspect saved frp Store definitions on a running client.

Usage:
  rfrpc store ls [proxies|visitors] -c <FILE> [--mode frp] [-j]
  rfrpc store get proxy|visitor <NAME> -c <FILE> [--mode frp] [-j]
  rfrpc store explain proxy|visitor <NAME> -c <FILE> [--mode frp] [-j]

  ls, list       List both kinds or a single collection
  get            Select an exact stored name in one collection
  explain        Show file and Store precedence, applied revision and fallback (rfrpc only)
  -j, --json     Print the same safe summary as JSON

Uses webServer credentials. Requires Store access on frpc or rfrpc.
ENABLED is the saved flag. Check 'rfrpc status' for live proxies.
Names are local and do not include the gateway's user prefix.
AFTER DELETE shows the candidate from the loaded file if the Store entry
is removed. MATCH compares local definitions. It does not imply a live route.
REJECTED is the last Store publication failure across the whole client.

Examples:
  rfrpc store -c launch.toml
  rfrpc store proxy docs --mode frp -c frpc.toml -j
  rfrpc store explain proxy docs --mode frp -c frpc.toml
  rfrpc store get visitor files --mode frp -c frpc.toml";

fn collection(value: &str) -> Result<StoreKind> {
    match value {
        "proxy" | "proxies" => Ok(StoreKind::Proxy),
        "visitor" | "visitors" => Ok(StoreKind::Visitor),
        _ => bail!("expected proxy or visitor, see rfrpc help store"),
    }
}

#[derive(Serialize)]
struct Summary {
    kind: &'static str,
    name: String,
    #[serde(rename = "type")]
    ty: String,
    enabled: bool,
}

impl Summary {
    fn from_entry(kind: StoreKind, doc: &Value) -> Result<Self> {
        let name = doc["name"].as_str().context("missing Store name")?;
        let ty = doc["type"].as_str().context("missing Store type")?;
        let enabled = match &doc[ty]["enabled"] {
            Value::Bool(value) => *value,
            Value::Null => true,
            _ => bail!("invalid Store enable flag"),
        };
        let kind = match kind { StoreKind::Proxy => "proxy", StoreKind::Visitor => "visitor" };
        Ok(Self { kind, name: name.into(), ty: ty.into(), enabled })
    }
}

pub(super) async fn show(client: &Client, args: &[&str], json: bool) -> Result<()> {
    if let ["explain", kind, name] = args {
        let view = client.explain_store(collection(kind)?, name).await?;
        if json {
            println!("{}", serde_json::to_string(&view)?);
        } else {
            let source = |s| match s {
                RouteSource::File => "file", RouteSource::Store => "store", RouteSource::None => "none",
            };
            let flag = |value| match value { Some(true) => "yes", Some(false) => "no", None => "-" };
            println!("NAME\tFILE ON\tSTORE ON\tSELECTED\tAPPLIED\tMATCH\tAFTER DELETE\tREJECTED");
            println!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}", view.name.escape_debug(), flag(view.file_enabled),
                flag(view.store_enabled), source(view.selected_source), source(view.applied_source),
                flag(view.matches_applied), source(view.after_delete_source), flag(Some(view.store_apply_failed)));
            println!("Revisions (applied/desired)  {}/{}", view.applied_revision, view.desired_revision);
            if !view.selected_by_start { println!("Excluded by start"); }
            if view.draining { println!("Client is draining"); }
        }
        return Ok(());
    }
    let mut rows = Vec::new();
    let (kinds, name) = match args {
        [] | ["ls" | "list"] => (vec![StoreKind::Proxy, StoreKind::Visitor], None),
        ["ls" | "list", kind] | [kind] => (vec![collection(kind)?], None),
        ["get", kind, name] | [kind, name] => (vec![collection(kind)?], Some(*name)),
        _ => bail!("invalid Store query, see rfrpc help store"),
    };
    for kind in kinds {
        if let Some(name) = name {
            let doc = client.get_store(kind, name).await?;
            rows.push(Summary::from_entry(kind, &doc)?);
        } else {
            for doc in client.list_store(kind).await? {
                rows.push(Summary::from_entry(kind, &doc)?);
            }
        }
    }
    if json {
        println!("{}", serde_json::json!({"items": rows}));
    } else {
        println!("KIND\tNAME\tTYPE\tENABLED");
        for row in rows {
            println!("{}\t{}\t{}\t{}", row.kind, row.name.escape_debug(), row.ty, row.enabled);
        }
    }
    Ok(())
}

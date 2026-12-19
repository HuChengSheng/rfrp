//! Only the saved route identity and enable flag may reach CLI output.
use anyhow::{bail, Context, Result};
use rfrp_management::{Client, RouteSource, StoreKind};
use serde::Serialize;
use serde_json::Value;

pub(super) const HELP: &str = "Manage persistent mappings on a running native client.

  rfrpc store ls [-j]
  rfrpc store get NAME [-j]
  rfrpc store add NAME REMOTE:[HOST:]LOCAL[/tcp|/udp]
  rfrpc store set NAME REMOTE:[HOST:]LOCAL[/tcp|/udp]
  rfrpc store add|set -f ENTRY.toml
  rfrpc store rm NAME

Select the client with -c FILE or use the current directory. Enable local_reload,
dynamic_services and store_file at startup. The containing directory must be writable.
Use --dry-run to check an edit locally, --if-revision N to guard a write and -j for JSON.
Add requires a new name. Set replaces a complete stored entry. File entries stay separate.
Example: rfrpc store add web 6000:8080
         rfrpc store set web 6000:8081 --if-revision 1
         rfrpc store rm web --if-revision 2

Inspect saved frp Store definitions on a running client.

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

pub(super) async fn native(
    socket: &std::path::Path, args: &[&str], timeout: std::time::Duration, dry_run: bool, json: bool,
) -> Result<()> {
    use anyhow::ensure;
    use rfrp_native::config::{StoreEdit, StoreEntry};
    let mut words = Vec::new();
    let mut guard = None;
    let mut file = None;
    let mut args = args.iter().copied();
    while let Some(word) = args.next() {
        match word {
            "--if-revision" => {
                ensure!(guard.is_none(), "duplicate --if-revision");
                guard = Some(args.next().context("missing revision")?.parse::<u64>().context("expected numeric Store revision")?);
            }
            "-f" | "--file" => {
                ensure!(file.is_none(), "duplicate Store file option");
                file = Some(args.next().context("missing Store entry file")?);
            }
            _ => words.push(word),
        }
    }
    let mut filter = None;
    let edit = match (words.as_slice(), file) {
        ([] | ["ls" | "list"], None) => None,
        (["get", name], None) => { filter = Some(*name); None }
        (["rm" | "remove", name], None) => Some(StoreEdit::Remove { name: (*name).into() }),
        ([verb @ ("add" | "set"), rest @ ..], file) => {
            let entry: StoreEntry = match (rest, file) {
                ([name, raw], None) => crate::quick::store_mapping(name, raw)?,
                ([], Some(path)) => {
                    let path = std::path::Path::new(path);
                    let text = rfrp_config::discovery::read(path)?;
                    rfrp_config::discovery::decode(path, &text)?
                }
                _ => bail!("use NAME REMOTE:[HOST:]LOCAL[/udp] or -f ENTRY.toml"),
            };
            Some(if *verb == "add" { StoreEdit::Add {entry} } else { StoreEdit::Set {entry} })
        }
        _ => bail!("invalid native Store command. Run 'rfrpc help store'"),
    };
    let write = edit.is_some();
    ensure!(write || (!dry_run && guard.is_none()), "use --dry-run and --if-revision with add, set or rm");
    let mut reply = crate::native_admin::store(socket, timeout, edit, guard, dry_run).await?;
    if write {
        ensure!(reply["dry_run"] == dry_run && reply["store_revision"].is_u64(), "invalid Store result");
        if json { println!("{reply}"); }
        else {
            println!("{} revision {} ({} entries)", if dry_run { "Proposed Store" } else { "Store" },
                reply["store_revision"], reply["store_entries"]);
            if dry_run { println!("Local preview only. No changes saved. The gateway checks permissions and ports on apply."); }
        }
        return Ok(());
    }
    if let Some(name) = filter {
        let rows = reply["entries"].as_array_mut().context("invalid Store list")?;
        rows.retain(|entry|entry["name"]==name);
        ensure!(!rows.is_empty(),"Store entry not found");
    }
    if json { println!("{reply}"); return Ok(()); }
    println!("Store revision     {}",reply["revision"]);
    println!("NAME\tTYPE\tPORT/BIND\tTARGET");
    for row in reply["entries"].as_array().context("invalid Store list")? {
        let field = |key:&str| row[key].as_str().unwrap_or("-").escape_debug().to_string();
        let (port,target) = if row["kind"]=="access" {
            (field("bind"), format!("{}/{}",field("provider"),field("service")))
        } else {
            (match row["port"].as_u64() { Some(0)=>"auto".into(), Some(p)=>p.to_string(), None=>"private".into() }, field("target"))
        };
        println!("{}\t{}\t{port}\t{target}",field("name"),field("type"));
    }
    Ok(())
}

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

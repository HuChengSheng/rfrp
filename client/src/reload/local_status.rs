//! Local frp status uses a separate namespace and a read-only request enum.
//! No control, file, token or Store access is available on this listener.
use crate::status::Status;
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{path::Path, time::Duration};

#[cfg(any(unix, windows))]
use rfrp_native::local;

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Query {
    Status {},
    FilteredStatus { name: Option<String>, kind: Option<String> },
    Session {},
    Heartbeat {},
    Keepalive {},
    Paths { name: Option<String>, after: Option<String> },
    Datagrams { name: Option<String>, after: Option<String> },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema_version: u8,
    query: Query,
}

#[cfg(any(unix, windows))]
const REQUEST_LIMIT: usize = 16 * 1024;
#[cfg(any(unix, windows))]
const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;

#[cfg(any(unix, windows))]
fn respond(state: &Status, input: &[u8]) -> Result<Vec<u8>> {
    let request: Request = serde_json::from_slice(input)?;
    ensure!(request.schema_version == 1, "unsupported local status version");
    let answer = match request.query {
        Query::Status {} => state.snapshot(),
        Query::FilteredStatus { name, kind } => {
            ensure!(name.is_some() || kind.is_some(), "missing status filter");
            super::validate_status(name.as_deref(), kind.as_deref())?;
            state.filtered_snapshot(name.as_deref(), kind.as_deref())
        }
        Query::Session {} => state.session(),
        Query::Heartbeat {} => state.heartbeat(),
        Query::Keepalive {} => state.keepalive(),
        Query::Datagrams { name, after } => {
            ensure!(name.is_none() || after.is_none(), "conflicting visitor filters");
            ensure!(name.as_deref() != Some("") && after.as_deref() != Some(""), "empty visitor filter");
            state.datagrams(name.as_deref(), after.as_deref())
        }
        Query::Paths { name, after } => {
            ensure!(name.is_none() || after.is_none(), "conflicting path filters");
            ensure!(name.as_deref() != Some("") && after.as_deref() != Some(""), "empty path filter");
            state.paths(name.as_deref(), after.as_deref())
        }
    };
    Ok(serde_json::to_vec(&answer)?)
}

#[cfg(any(unix, windows))]
pub(super) async fn bind(file: &Path) -> Result<local::Listener> {
    let address = crate::native_admin::instance_address(file, "rfrpc-frp")?;
    local::Listener::bind(&address).await.context("bind local frp status")
}

#[cfg(any(unix, windows))]
pub(super) async fn serve(listener: local::Listener, state: Status) -> Result<()> {
    crate::native_admin::serve(listener, REQUEST_LIMIT, RESPONSE_LIMIT, move |bytes| respond(&state, bytes)).await
}

#[cfg(any(unix, windows))]
pub(super) async fn read<T: DeserializeOwned>(file: &Path, timeout: Duration, query: Query) -> Result<T> {
    ensure!(!timeout.is_zero(), "client management request timed out before sending");
    let address = crate::native_admin::instance_address(file, "rfrpc-frp")?;
    let body = serde_json::to_vec(&Request { schema_version: 1, query })?;
    ensure!(body.len() <= REQUEST_LIMIT, "local status request too large");
    tokio::time::timeout(timeout, async {
        let mut socket = local::connect(&address).await.context(
            "local frp status unavailable. Check the running rfrpc, configuration path and OS account. Official frpc requires webServer.port"
        )?;
        local::send(&mut socket, &body).await?;
        let bytes = local::receive(&mut socket, RESPONSE_LIMIT).await?;
        serde_json::from_slice(&bytes).context("invalid local frp status response")
    }).await.context("client management request timed out")?
}

#[cfg(not(any(unix, windows)))]
pub(super) async fn read<T: DeserializeOwned>(_: &Path, _: Duration, _: Query) -> Result<T> {
    anyhow::bail!("local frp status requires Unix or Windows")
}

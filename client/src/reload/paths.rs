use super::{json_reply, reply, Reply};
use crate::status::Status;
use anyhow::{Context, Result};
use hyper::StatusCode;
use percent_encoding::percent_decode_str;
use serde_json::Value;

pub(super) const HELP: &str = "Show the paths used by XTCP visitors on a running rfrpc.

Usage:
  rfrpc path -c <FILE> [--mode frp] [-n <NAME> | --after <NAME>] [-j]

Alias: paths

  -n, --name <NAME>    Match the exact visitor name (also --name=NAME)
      --after <NAME>   Start after this name (100 visitors per page)
  -j, --json           Include bytes, negotiation results, NAT mode, role and last fallback

Uses the configured webServer when enabled, otherwise same-user local IPC.
Use --local --mode frp with the raw file to skip parsing and query only IPC.
READY describes tunnel availability. DIRECT and STCP count current streams.
KCP waits for an initial yamux ping reply before opening a direct stream.
KCP-MS (JSON negotiation.last.kcp_startup_ms) measures transport startup
including that wait. A failed startup reports FAILURE transport. A dash
means the negotiation never reached KCP or used another transport.
MODE and ROLE show the last tunnel negotiation, if the gateway returned a strategy.
JSON peer_pinned shows whether natTraversal.rfrpPeerEndpoint restricts the UDP peer.
natTraversal.rfrpStunThird enables one extra observation for steps of 6-32.
JSON negotiation.last.stun.step_check shows the local result. A peer address
derived from three observations reports port_source = predicted_step. A peer
address derived from a small step of 1-5 reports predicted.
multi_listen reports rfrpMultiListen. A successful path using an additional
STUN mapping shows negotiation.last.port_source = extra_listener.
negotiation.last.listener_side identifies local (visitor), peer (provider)
or both when the selected tunnel uses extra listeners.
Extra listeners may reuse either of the first two observed IPv4 addresses.
The limit is four extra sockets per attempt. A third address is excluded.
peer_port_learning reports rfrpLearnPeerPort. For successful mode 0/2/4 learning,
negotiation.last.port_source is verified_source, observed or predicted.
Mode 0 can verify a new peer port from either side when both mappings
are irregular and at least one observed mapping is still reachable.
peer_challenge reports rfrpPeerChallenge. A mode 0/2/4 sender that confirmed
a stock frpc receiver's UDP port reports port_source = frp_challenge.
When both mappings are irregular, mode 0 requires a reachable observed
port on the sender. A reply to an exact STUN mapping reports observed.
A successful connection using a local interface candidate reports assisted.
Default mode 2/4 uses the original socket. On success, port_source shows
observed (a STUN mapping), predicted (one regular step) or extra_listener
(an additional mapping advertised by the peer).
With rfrpStunRetry, negotiation.last.stun reports servers_tried, requests
and retransmissions without exposing STUN or peer addresses.
With rfrpStunSecondary, configured_pairs_tried counts attempts using the
explicit pair of STUN services. Zero means no usable pair was resolved.
JSON stun_policy shows the revision, secondary and retry settings for the
next discovery. last_stun_revision identifies the last policy used, even
if that discovery failed. Reloading STUN settings keeps live tunnels.
NAT and BEHAVIOR show this visitor's mapping at the latest direct attempt.
JSON nat includes the attempt number, policy revision, port delta and STUN
counts. A dash means no complete pair. Reading status sends no probes.
ATTEMPTS and FAILURES count tunnel negotiations and failed negotiations.
FAILURE shows the last completed negotiation's failure category or a dash.
FAST shows whether early fallback is enabled for this visitor.
With FAST, direct_closed means an established tunnel ended before the
next negotiation was allowed. New requests immediately use fallbackTo.
The cooldown starts at negotiation, not at disconnect. Existing streams
are never replayed. direct_error includes a failed negotiation.
RELAY-ONLY shows rfrpRelayOnly. When enabled, fallbackTo must name an STCP
visitor. This hop skips discovery and warmup, and never retries direct on
relay failure. Enabling it cancels this hop's direct opens and direct streams.
JSON relay_only is the active policy. A deliberate relay has reason relay_only.
FIRST shows rfrpServerFirst. Enable only for protocols where the backend
sends first. The first decoded byte must arrive within fallbackTimeoutMs,
including tunnel setup. first_byte_timeout or first_byte_error transfers
the unopened request to fallbackTo. No client payload has been sent.
JSON server_first is the live switch. last.server_first is the decision.
LIMIT-MS is the effective direct wait per hop (maximum 20000 ms).
WAITING counts streams currently opening a direct path here. Changing
fallbackTimeoutMs or rfrpFastFallback preserves pending waits and live streams.
With rfrpAdaptiveFallback and fallbackTo, a failed negotiation caps new
waits at 1000 ms for 60 s or until a successful negotiation. JSON
adaptive_fallback shows the switch and adaptive_limited shows a reduced wait.
Changing this switch leaves pending waits and live streams intact.
REVOKED (JSON policy_cancellations) counts pending direct opens cancelled by
a peer policy, peer timeout or relay-only change. These callers must reconnect.
RESETS (JSON caller_resets) counts local TCP errors detected before path
selection at this entry. Half-closed callers can still receive a response.
These cancellations leave FAILED, LAST and other callers unchanged.
JSON last and last_fallback retain the direct_timeout_ms and fast_fallback
used for that decision. direct_wait_ms is the actual time spent waiting.
VIA-XTCP counts fallback streams that reached a different XTCP tunnel.
NEXT names the next visitor. JSON fallback counts all successful handoffs
including via_xtcp. Do not sum path rows across a fallback chain.
Changing fallbackTo alone keeps established primary streams. Pending opens
at this hop and streams routed through the old edge are cancelled. JSON
fallback_changes counts live changes. last_fallback.fallback_visitor names
the next visitor used for the most recent successful handoff.
KEEP shows keepTunnelOpen. RETRIES counts automatic retries after startup.
NEXT-MS is the wait for automatic recovery. A dash means disabled, busy
or connected. JSON keep_tunnel_open includes available_retries and last_trigger.
LAST-CLOSE is the last established tunnel's disconnect reason, even after
recovery. JSON peer_timeout_seconds shows the optional rfrpPeerTimeout
override. disconnects excludes failed negotiations and policy changes.
FAILED counts stream opens where no path succeeded. LAST, MS and REASON
describe the latest stream opening.

Example:
  rfrpc path -c visitor.toml --mode frp -n access -j";

pub(super) const DATAGRAM_HELP: &str = "Show SUDP visitor source usage and packet drops.

Usage:
  rfrpc dg [NAME] -c <FILE> [--mode frp] [-j|--json]
  rfrpc datagrams -c <FILE> [-n <NAME> | --after <NAME>]

Uses the running visitor's webServer or same-user local IPC.
Use --local --mode frp with the raw file to skip parsing and query only IPC.
SOURCES and LIMIT refer to one visitor. SESSION and CAP cover all SUDP
visitors in this login. A dash means no extra session cap. Only new sources
are subject to a reduced limit. Entries expire after 30 seconds of inactivity.
UP and DOWN count payload datagrams. Use -j for drops by reason, including
visitor_limit, session_limit and open_error. No source addresses are returned.
Use --after with next_after for the next page of up to 100 visitors.

Example:
  rfrpc dg dns --mode frp -c reader.toml -j";

pub(super) fn print_datagrams(data: &Value, json: bool) -> Result<()> {
    let rows = data["items"].as_array().context("missing SUDP visitor list")?;
    if json { println!("{data}"); return Ok(()); }
    println!("NAME\tTARGET\tPORT\tLISTEN\tCONNECTED\tSOURCES\tLIMIT\tSESSION\tCAP\tUP\tDOWN\tDROPPED\tEXPIRED");
    for row in rows {
        let cells = ["name", "target", "bind_port", "listening", "connected", "active_sources",
                     "source_limit", "session_sources", "session_limit", "sent_packets", "received_packets",
                     "dropped_packets", "expired_sources"].map(|field| match &row[field] {
            Value::String(s) => s.escape_debug().to_string(),
            v @ (Value::Number(_) | Value::Bool(_)) => v.to_string(),
            _ => "-".to_owned(),
        });
        println!("{}", cells.join("\t"));
    }
    if let Some(after) = data["next_after"].as_str() { println!("Next page: --after {after:?}"); }
    Ok(())
}

pub(super) fn get(status: &Status, query: Option<&str>) -> Reply {
    visitor_page(query, |name, after| status.paths(name, after))
}

pub(super) fn visitor_page(query: Option<&str>, page: impl FnOnce(Option<&str>, Option<&str>) -> Value) -> Reply {
    let invalid = || reply(StatusCode::BAD_REQUEST, "expected one visitor name or cursor");
    let Some(query) = query.filter(|s| !s.is_empty()) else {
        return json_reply(StatusCode::OK, page(None, None));
    };
    let Some((key, raw)) = query.split_once('=') else { return invalid() };
    if raw.is_empty() || raw.contains('&') || raw.split('%').skip(1).any(|part|
        !part.as_bytes().get(..2).is_some_and(|p| p.iter().all(u8::is_ascii_hexdigit))) {
        return invalid();
    }
    let raw = raw.replace('+', " ");
    let Ok(value) = percent_decode_str(&raw).decode_utf8() else { return invalid() };
    match key {
        "name" => json_reply(StatusCode::OK, page(Some(&value), None)),
        "after" => json_reply(StatusCode::OK, page(None, Some(&value))),
        _ => invalid(),
    }
}

pub(super) fn print(data: &Value, json: bool) -> Result<()> {
    let rows = data["items"].as_array().context("missing client path list")?;
    if json {
        println!("{data}");
        return Ok(());
    }
    println!("NAME\tTARGET\tPROTO\tREADY\tDIRECT\tSTCP\tFAILED\tLAST\tMS\tREASON\tMODE\tROLE\tATTEMPTS\tFAILURES\tFAILURE\tFAST\tVIA-XTCP\tNEXT\tKEEP\tRETRIES\tNEXT-MS\tLAST-CLOSE\tKCP-MS\tLIMIT-MS\tWAITING\tFIRST\tRELAY-ONLY\tNAT\tBEHAVIOR\tRESETS\tREVOKED");
    for row in rows {
        let last = &row["last"];
        let negotiation = &row["negotiation"];
        let keep = &row["keep_tunnel_open"];
        let stcp = row["fallback"]["active"].as_u64().map(|total|
            Value::from(total.saturating_sub(row["via_xtcp"]["active"].as_u64().unwrap_or_default())))
            .unwrap_or(Value::Null);
        let columns = [&row["name"], &row["target"], &row["protocol"], &row["ready"],
            &row["direct"]["active"], &stcp, &row["failed"],
            &last["path"], &last["elapsed_ms"], &last["reason"],
            &negotiation["last"]["mode"], &negotiation["last"]["role"],
            &negotiation["attempts"], &negotiation["failures"], &negotiation["last"]["failure"],
            &row["fast_fallback"], &row["via_xtcp"]["active"], &row["fallback_visitor"],
            &keep["enabled"], &keep["background_retries"], &keep["next_in_ms"],
            &row["last_disconnect"], &negotiation["last"]["kcp_startup_ms"],
            &row["direct_timeout_ms"], &row["waiting"], &row["server_first"], &row["relay_only"],
            &row["nat"]["nat_type"], &row["nat"]["behavior"], &row["caller_resets"],
            &row["policy_cancellations"]].map(|v| match v {
                Value::String(s) => s.escape_debug().to_string(),
                Value::Bool(_) | Value::Number(_) => v.to_string(),
                _ => "-".to_owned(),
            });
        println!("{}", columns.join("\t"));
    }
    if let Some(name) = data["next_after"].as_str() {
        println!("Next page: --after {:?}", name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[tokio::test]
    async fn xtcp_paths_query_escapes_names_and_rejects_ambiguous_inputs() {
        let status = Status::new(true);
        let cfg = crate::config::Visitor { name: "path + %&=?/#".into(), ..Default::default() };
        status.register_path(&cfg, "service", None);
        let response = get(&status, Some("name=path%20%2B%20%25%26%3D%3F%2F%23"));
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap()["items"][0]["name"], cfg.name);
        for query in ["name=", "name=%zz", "after=%ff", "after=xx&name=yy", "name=x&name=y", "other=x"] {
            assert_eq!(get(&status, Some(query)).status(), StatusCode::BAD_REQUEST, "{query}");
        }
    }
}

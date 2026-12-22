use super::{paths, store_view};

const HELP: &str = "Reload the running client's configuration.

Usage:
  rfrpc reload -c <FILE> [--mode native] [--dry-run | --if-preview <ID>] [-j]
  rfrpc reload -c <FILE> [--mode frp] [--dns] [--strict_config=false]

Native: set local_reload = true at startup to enable same-user local reload.
Change services.target for TCP, UDP or HTTP bridges. By default existing connections
retain their original target. Set target_per_request = true in [services.plugin]
to route new HTTP requests or RPCs on existing connections to the updated target.
In-flight requests keep their origin. Also set dynamic_services = true on a supported
gateway connection to add TCP or UDP services, remove services, move ports or
change service compression. The default in transport.compression is auto.
It applies to inherited services and new private access requests.
Existing connections retain their policy. Check new connections with
'rfrps conn --comp'. Restart rfrpc after changing the gateway address, client_id,
auth, TLS, transport protocol, encryption, multiplexing, logging or reload flags.
Set dynamic_pool = true at startup to reload transport.pool_count.
Omit it or use 'auto' for elastic independent connections (1, 4, 10, 16
up to the gateway limit). Use 1..16 for a fixed target or 0 to disable it. Transfers stay
open. Use 'rfrpc info' to check the requested and negotiated pool sizes.
Set dynamic_pool_limit = true to allow 'rfrps reload pool' to adjust the
gateway limit without granting local reload access.
Moving or removing a port closes its streams. Preview checks the local file.
The gateway checks port grants and listener availability when applying.
With dynamic_services = true, edit [[access]] to add, move, replace or remove
ptcp and pudp loopback listeners. Applying checks the gateway access list
and binds new ports before switching. Removed or replaced entries close
their connections. Reordering keeps them open. VNET changes require restart.
  rfrpc reload -c rfrpc.toml --dry-run
  rfrpc reload -c rfrpc.toml --if-preview <ID>
Set dynamic_backends = true (alias dynamic_plugins) at startup to change built-in backends.
Replacing a plugin or its policy closes existing streams on that service.
Preview lists plugin types and affected services without credentials.
Adding a new service with a plugin also requires dynamic_services = true.
  --dry-run          Validate and show affected services and a preview ID
  --if-preview <ID>  Apply only if the preview still matches
  -j, --json         Print the native reload result as JSON
Use 'rfrpc info --mode native -c <FILE>' to check the active target revision
even when the edited TOML cannot be parsed.

frp: reload proxies, visitors and STUN settings. Configure webServer.port on the
client. webServer.tls selects HTTPS and trustedCaFile selects a private CA.
  --dns              Also apply dnsServer for future dials, STUN and probes.
                     Omit dnsServer in the file to use the system resolver.
                     Named UDP/SUDP backends restart. Use info -j to check
                     dns_revision and custom_dns. Requires rfrpc.
Login, transport and management settings take effect at startup.
Use 'rfrpc cfg' to check the last save, reload and route revisions.";
const STATUS_HELP: &str = "Show native or frp client proxy status.

Usage:
  rfrpc status [NAME] -c <FILE> [--mode frp] [-t TYPE] [-H|-T] [-j|--json]
  rfrpc st --config-dir <DIR> [--mode frp] [-j|--json]

Alias: st

  -c, --config <FILE>     Show proxy details, plugin errors and visitor TLS information
  -n, --name <NAME>       Exact local proxy or service name (also positional)
  -t, --type <TYPE>       tcp, udp, http, https or tcpmux
                          Private services use ptcp/pudp/vnet in native mode and stcp/sudp/xtcp in frp mode
  -H, --health            Show gateway route health (native) or backend probes (frp)
  -T, --tls2raw           Show TLS handshakes and backend dials for TLS-to-TCP services
  -d, --config-dir <DIR>  Query clients in a trusted directory recursively (alias: --config_dir)
      --local              Only use same-user IPC by path with --mode frp. Skip all file parsing.
  -j, --json              Print JSON for scripts

Native clients use same-user local IPC. Run 'rfrpc info -c <FILE>' for details.
RESET counts handled endpoint resets. POLICY-CLOSED counts policy cancellations.
FAILED includes backend dial, framing and transport failures. These are native
work streams, not HTTP request outcomes. See services[].work in 'rfrpc info -j'.
For a single file, --mode native locates the running client even with invalid TOML.
Use 'rfrpc st docs -H' for the gateway's current routing decisions. No extra
backend probes are sent. HEALTHY, UNHEALTHY, PENDING and UNCHECKED count routes.
Mixed means the routes have different states. Unrouted means the gateway has
no matching route. Unavailable means the health query did not return a result.
JSON adds route_health to each service. Local access listeners have no probe.
In frp mode, rfrpc shows registration attempts and the remaining wait
before retrying (milliseconds). A dash means no retry is scheduled.
Official frpc omits these columns.
Use 'rfrpc st docs -H -c agent.toml --mode frp' for backend health.
PENDING means no result yet. DEGRADED means the last check failed but
the proxy is still eligible. FAILS is the current consecutive count.
LIMIT is healthCheck.maxFailed. HTTP is the final response status.
HOPS counts HTTP redirects followed (at most 9). CROSS indicates an origin
change. The probe drops configured headers when following a different origin.
A dash means no data. Official frpc does not expose probe details.
JSON keeps the full status including health when available.
Use 'rfrpc st docs -T' for a native TLS-to-TCP service or add --mode frp -c frpc.toml for tls2raw.
TLS counts completed visitor handshakes. DIAL counts backend TCP attempts
after TLS succeeds. FAIL and TIMEOUT are separate. A dash means unavailable.
Counters survive local changes within one registration. JSON retains all rows.
XTCP provider JSON includes peer_pinned, peer_port_learning, peer_challenge
and multi_listen. Use 'rfrpc path' for the visitor.
Use 'rfrpc st -t xtcp' for provider-side direct traffic. QUIC and KCP
count active local transports. STREAMS counts active logical streams.
TWO-WAY counts streams with payload in both directions since registration.
RX(B) and TX(B) count decoded bytes from and to the visitor. See
xtcp_provider in JSON for setup failures and totals. STCP is separate.
xtcp_provider.stun_policy describes the next discovery. last_stun_revision
shows the newest policy used by this provider, including failed attempts.
NAT and BEHAVIOR show the latest local observation for that policy.
JSON xtcp_provider.nat includes the attempt, policy revision, port delta
and STUN counts. No complete pair displays a dash. Queries send no probes.
LAST-CLOSE shows the latest local tunnel close reason. TIMEOUTS counts
confirmed idle or keepalive timeouts. Set rfrpPeerTimeout (4-60 seconds)
on the XTCP proxy to configure this provider independently of the visitor.
UDP and SUDP provider JSON includes datagrams.proxy and datagrams.session
source and queue use, plus datagrams.drops by reason. Use 'rfrpc dg' on
the SUDP visitor for local source usage.
Without webServer.port, file-based rfrpc uses same-user local IPC for st,
info, hb, ka, path and dg. Set rfrpLocalStatus = false to disable it or true to
require it. Remove this extension before using official frpc.
When webServer.port is set, use its credentials. HTTPS verifies the server
using trustedCaFile or system trust roots. Directory summaries are ordered by
file, with up to eight requests in flight. Failed queries keep other results
and return exit code 1. An offline native session can still answer a query.
For an invalid edit, use --local --mode frp with the raw file or directory.
This never contacts Web APIs. Web-only or stopped clients are unavailable.
Filters apply to a single file. An empty match returns success with no rows.
Exit 3 means a single management endpoint is missing or unavailable.

Examples:
  rfrpc st demo --mode frp -c frpc.toml
  rfrpc st --local --mode frp -d clients
  rfrpc st -t tcp -c agent.toml -j
  rfrpc st --mode frp -d clients --api-timeout 2s
  rfrpc status -c launch.toml -j";

const INFO_HELP: &str = "Show the client session, login state and counters.

Usage:
  rfrpc info -c <FILE> [--mode native|frp] [-j|--json]

In frp mode, use webServer when enabled, otherwise same-user local IPC.
Use --local --mode frp with the raw file to skip parsing and query only IPC.
Reconnects count successful logins after the first. Failed attempts count
transport or login failures. Retry time is the remaining wait in milliseconds.
With OIDC and NewWorkConns, work_credentials reports local token acquisition
for this session, including prewarmed streams. A missing file is retried up
to three times. Recovered counts requests resolved by these retries. Acquired
does not imply the gateway accepted the token. No credentials are displayed.
DNS revision shows the last applied resolver change. Use reload --dns to
change dnsServer. The resolver address is never printed here.
Use 'rfrpc st --mode frp -c <FILE>' to check individual proxy registrations.
Official frpc does not provide this session endpoint.

Use the same configuration path and OS account as the running client.
Native local status is enabled by default. Set local_status = false to opt out.
With native [log], info -j includes logging.instance_id, queued, dropped
and write_errors. Use level = \"debug\" to match flow_id across peers.
Use --mode native to inspect the running instance without parsing edited TOML.
Device SHA-256 identifies the current native TLS session. Reconnects load the
device certificate and key again. Trust root changes require a client restart.
Native traffic includes successfully completed work streams in the current session.
Sent means toward the gateway. Native counters reset when the session reconnects.";

pub(super) const TIMEOUT_HELP: &str = "\n  --api-timeout <DURATION>  Per management request, default 30s (e.g. 500ms, 2s or 1m30s).
Zero or negative durations expire immediately. A timeout does not undo a remote change.";
const DRAIN_HELP: &str = "Withdraw native mappings and local access listeners without exiting.

Usage
  rfrpc drain [-c <FILE>] [--mode native] [-j]

After withdrawal, existing streams can finish. UDP, PUDP, VNET and idle
standby connections do not extend the wait. The client stays available
for local status and stop. Reload and Store writes are disabled.
Check 'rfrpc info' for draining, drained or drain_failed. Run 'rfrpc stop' to exit.
Start a new client process to serve again. Requires local_status = true.";

const STOP_HELP: &str = "Stop one running client and release its connections and mappings.

Usage:
  rfrpc stop [-c <FILE>] [--mode native] [-g <DURATION>] [-j]
  rfrpc stop -c <FILE> [--mode frp] [-g <SECONDS>]

Native mode
  Stop immediately or use --grace 30s (also 30, 500ms, 2m) to wait for
  active streams before exiting. Expiry forces remaining connections closed.
  The default API timeout allows for this wait. Requires local_status = true.
  Use 'rfrpc drain' to withdraw listeners without exiting.
  SIGTERM and Ctrl+C allow up to 5 seconds. A second signal forces exit.

frp mode
  -g, --grace <SECONDS>  Withdraw routes and wait 1 to 20 seconds for active streams.
                         Covers TCP, HTTP, HTTPS, TCPMUX, STCP and XTCP connections.
                         UDP, SUDP, VirtualNet and idle tunnels do not extend the wait.
                         Requires rfrpc. An unsupported peer stays running.

Without --grace, stop immediately. In directory mode use the configuration file
of the selected client. HTTPS uses the same certificate verification as status.";

pub(super) fn command_help(verb: &str) -> Option<&'static str> {
    match verb {
        "reload" => Some(HELP),
        "status" | "st" => Some(STATUS_HELP),
        "info" => Some(INFO_HELP),
        "cfg" | "config-status" => Some("Show a running client's configuration status without fetching configuration contents.

Usage:
  rfrpc cfg --mode frp -c <FILE> [-j|--json]
  rfrpc config-status -c <FILE>

Requires rfrpc with webServer.port. A viewer account can read this status.
Use a separate, valid management file if the edited file no longer parses.
PENDING means a saved file is waiting for a successful reload.
DESIRED and APPLIED are route revisions. Check 'rfrpc st' for individual proxies.
Direct file edits and changes before the last restart are not tracked."),
        "hb" | "heartbeat" | "heartbeats" => Some("Show the current rfrpc application heartbeat.

Usage:
  rfrpc hb -c <FILE> [--mode frp] [-j|--json]
  rfrpc heartbeat -c <FILE>

Uses webServer when enabled, otherwise same-user local IPC.
Use --local --mode frp with the raw file to skip parsing and query only IPC.
SENT counts Ping writes, PONG counts replies.
AUTH FAIL counts skipped Pings when credentials were unavailable. AGE(ms)
measures time since the last Pong. LEFT(ms) is the remaining timeout.
An interval or timeout of off means that feature is disabled. Use 'rfrpc ka'
for yamux keepalive, and 'rfrpc info' for the last disconnect reason."),
        "ka" | "keepalive" | "keepalives" => Some("Show yamux keepalive for the running frp client.

Usage:
  rfrpc ka -c <FILE> [--mode frp] [-j|--json]
  rfrpc keepalive -c <FILE>

Uses webServer when enabled, otherwise same-user local IPC.
Use --local --mode frp with the raw file to skip parsing and query only IPC.
SENT and ACK count local probes and matching replies.
AGE(ms) is time since the last reply. PENDING(ms) is the age of a pending probe.
QUIC and independent connections have no yamux keepalive."),
        "path" | "paths" => Some(paths::HELP),
        "dg" | "datagrams" => Some(paths::DATAGRAM_HELP),
        "store" => Some(store_view::HELP),
        "stop" => Some(STOP_HELP),
        "drain" => Some(DRAIN_HELP),
        _ => None,
    }
}

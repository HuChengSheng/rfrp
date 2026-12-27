use anyhow::{bail, Context, Result};
use std::path::PathBuf;

pub enum Action {
    Print(String),
    Query(Vec<String>),
    Serve {
        config: PathBuf,
        mode: Option<String>,
        socket: Option<PathBuf>,
    },
}

struct Command {
    name: &'static str,
    aliases: &'static [&'static str],
    description: &'static str,
    example: &'static str,
    resource: bool,
}

const COMMANDS: &[Command] = &[
    Command { name: "status", aliases: &[], description: "Show uptime, clients, live counts by proxy type and Tokio task and queue counts.", example: "status -j", resource: false },
    Command { name: "info", aliases: &[], description: "Show effective configuration, loaded certificates and server status.", example: "info --json", resource: false },
    Command { name: "certificates", aliases: &["certificate", "cert"], description: "Show gateway or live client TLS certificates and expiry dates.", example: "cert -j", resource: true },
    Command { name: "users", aliases: &["user", "usr"], description: "Show global access and named accounts with their methods, ports and session counts.", example: "get users office -j", resource: true },
    Command { name: "clients", aliases: &["client"], description: "List sessions with native work pool counters or frp port quotas.", example: "get clients -o json", resource: true },
    Command { name: "quotas", aliases: &["quota"], description: "Show native session and service usage or frp registration and port quotas.", example: "quota nas", resource: true },
    Command { name: "registrations", aliases: &["reg"], description: "Show proxy registration decisions for each live frp control session.", example: "reg nas", resource: true },
    Command { name: "plugins", aliases: &["plugin", "pl"], description: "Show server HTTP plugin callbacks and failures in frp mode.", example: "pl --op NewProxy", resource: true },
    Command { name: "ssh-keys", aliases: &["ssh"], description: "Show the active SSH host key and live client fingerprints.", example: "ssh", resource: true },
    Command { name: "pools", aliases: &["pool"], description: "Show work connection pools and assignments by client session.", example: "pool nas", resource: true },
    Command { name: "transports", aliases: &["transport", "ts"], description: "Show transport, TLS and multiplexing for each native or frp session.", example: "ts nas", resource: true },
    Command { name: "heartbeats", aliases: &["heartbeat", "hb"], description: "Show control heartbeats and timeout budgets by session.", example: "hb nas", resource: true },
    Command { name: "keepalives", aliases: &["keepalive", "ka"], description: "Show yamux probes and acknowledgements by frp session.", example: "ka nas", resource: true },
    Command { name: "proxies", aliases: &["proxy"], description: "List registered proxies by name, port, domain, group or session.", example: "get proxy demo", resource: true },
    Command { name: "datagrams", aliases: &["udp"], description: "Show public UDP sources, limits and discarded datagrams per mapping.", example: "udp 6000 -j", resource: true },
    Command { name: "connections", aliases: &["connection", "conn"], description: "List active connections by public port, proxy or session.", example: "conn -p 6000", resource: true },
    Command { name: "events", aliases: &["event", "ev"], description: "Show recent client and proxy events, newest first.", example: "ev nas -j", resource: true },
];

fn lookup(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name || c.aliases.contains(&name))
}

fn resource_list() -> String {
    COMMANDS.iter().filter(|c| c.resource)
        .map(|c| format!("  {:<12} {}\n               Aliases: {}\n", c.name, c.description, c.aliases.join(", ")))
        .collect()
}

fn root_help() -> String {
    let mut text = String::from("rfrps - Native TCP/UDP and frp-compatible gateway\n\nUsage:\n  rfrps                    Load or create ./rfrps.toml (TLS 1.3, TCP 7443)\n  rfrps --no-web           Initialize without a dashboard\n  rfrps admin reset [-c FILE]  Reset the dashboard password on disk\n  rfrps -c <CONFIG_FILE> [--admin-socket <PATH>]\n  rfrps --mode frp -c <FRPS_FILE> [--admin-socket <PATH>]\n  rfrps <COMMAND> [OPTIONS]\n\nCommands:\n");
    text.push_str("  verify       Check configuration and local credentials offline.\n");
    text.push_str("  migrate      Preview legacy INI or save a new frp JSON configuration. (mig)\n");
    text.push_str("  identity     Create, sign and renew native identities offline. (id, id rd)\n");
    text.push_str("  reload       Reload grants, accounts, routes, private rules, TLS, visitor TLS or pool limit (grants, users, routes, private, tls, vhost, pool).\n");
    text.push_str("  dashboard    Read frps v0.72.0 or rfrps dashboard v2. Try 'rfrps help dash'. (dash)\n");
    for c in COMMANDS {
        text.push_str(&format!("  {:<12} {}", c.name, c.description));
        if !c.aliases.is_empty() { text.push_str(&format!(" ({})", c.aliases.join(", "))); }
        text.push('\n');
    }
    text.push_str("  get          Query accounts, clients, registrations, plugins, SSH keys, quotas, pools, transports, heartbeats, keepalives, proxies, connections or events.\n  help         Show help for a command or resource.\n\nOptions:\n  -c, --config <FILE>       Select the native, launch or upstream configuration.\n      --mode <native|frp>   Native is the default. Select frp for an upstream configuration.\n      --workers <N|auto>    Default auto uses available CPUs. Positive N is capped at twice that count.\n      --codec-capacity <N|auto>  Native codec jobs and idle cache entries per process.\n                            Default 8 per worker. Manual range 2 to 16 per worker.\n      --strict_config[=true|false]     Reject unknown modern frp config fields (default true).\n      --allow-unsafe=TokenSourceExec   Allow a local credential helper (native or frp).\n      --admin-socket <PATH> Select the local management socket.\n  -v, -V, --version         Print product and compatibility versions.\n  -h, --help                Show help.\n\nExamples:\n  rfrps -c launch.toml\n  rfrps --workers 2 --codec-capacity 16 -c launch.toml\n  rfrps status\n  rfrps pool nas\n  rfrps ts -T quic\n  rfrps proxy 6000\n  rfrps conn nas-ssh -j\n  rfrps ev nas\n  rfrps help get connections");
    text
}

fn get_help() -> String {
    format!("Query a running rfrps instance.\n\nUsage:\n  rfrps get <RESOURCE> [OPTIONS]\n\nResources:\n{}\nExamples:\n  rfrps get clients\n  rfrps get pools --client nas\n  rfrps get transports --transport quic\n  rfrps get proxies --port 6000\n  rfrps get connections --proxy nas-ssh -o json\n  rfrps get events --client nas\n  rfrps get connections --help", resource_list())
}

fn query_help(command: &Command) -> String {
    let positional = match command.name {
        "users" => " [ACCOUNT]",
        "certificates" | "ssh-keys" => " [CLIENT_ID]",
        "clients" | "registrations" | "quotas" | "pools" | "transports" | "heartbeats" | "keepalives" | "events" => " [CLIENT_ID]",
        "proxies" | "datagrams" => " [NAME|PORT]",
        "connections" => " [PROXY]",
        "plugins" => " [PLUGIN]",
        _ => "",
    };
    let mut text = format!("{}\n\nUsage:\n  rfrps {}{positional} [OPTIONS]\n", command.description, command.name);
    if command.resource {
        text.push_str(&format!("  rfrps get {}{positional} [OPTIONS]\n\nAliases: {}\n", command.name, command.aliases.join(", ")));
    } else if !command.aliases.is_empty() {
        text.push_str(&format!("\nAliases: {}\n", command.aliases.join(", ")));
    }
    text.push_str("\nOptions:\n");
    if command.name == "info" {
        text.push_str("  Native [log] adds data.logging to info -j. Check queued, dropped and write_errors.\n  At debug level, flow_id joins work events to the client and mapping_id to 'rfrps conn'.\n");
    }
    if command.name == "pools" {
        text.push_str("  -d, --details             Show the requested size, session limit and reload state.\n");
        text.push_str("  -w, --wait                Show pending requests and outcomes for pool misses.\n");
    }
    if command.name == "certificates" {
        text.push_str("      --clients             List online sessions, including those without a client certificate.\n      --expires-in <DAYS>   Only client leaves expiring in this many days or already expired.\n  -T, --transport <PROTOCOL>  Select online client sessions by transport (frp mode).\n");
    }
    if matches!(command.name, "proxies" | "datagrams") {
        text.push_str("  -n, --name <NAME>         Match the full registered name, including any frp user prefix.\n                            A numeric positional argument selects a port. Use --name for numeric names.\n");
        text.push_str("  -a, --annotation <KEY=VALUE>  Match a proxy annotation. Repeat for additional keys.\n");
    }
    match command.name {
        "proxies" => text.push_str("  -p, --port <PORT>         Filter by the public port.\n      --domain <NAME>       Filter by a registered domain.\n      --group <NAME>        Filter by load-balancing group.\n"),
        "datagrams" => text.push_str("  -p, --port <PORT>         Filter by the public UDP port.\n  -s, --session <ID>        Match the control session ID.\n"),
        "connections" => text.push_str("  -p, --port <PORT>         Original public ingress port (1-65535).\n      --proxy <PROXY>       Filter by registered proxy name.\n  -w, --withdrawn           Show active connections whose original mapping has been withdrawn.\n"),
        _ => {}
    }
    if command.name == "events" {
        text.push_str("  -L, --login <ID>          Show one login and its mappings. Use LOGIN from 'rfrps ev'\n                            or data.items[].id from 'rfrps client -j'. A run ID may be reused.\n");
    }
    if matches!(command.name, "connections" | "events") {
        text.push_str("  -M, --mapping <ID>        Match one registration by proxy ID in this gateway process.\n                            Use the ID from 'rfrps proxy' or MAPPING from 'rfrps conn'.\n");
    }
    if matches!(command.name, "proxies" | "datagrams" | "connections" | "events") {
        text.push_str("  -l, --local-name <NAME>   Match the configured proxy name in frp mode. Use -u to select one owner.\n                            The gateway strips one exact login prefix. JSON includes local_name.\n");
    }
    if matches!(command.name, "clients" | "registrations" | "quotas" | "pools" | "transports" | "heartbeats" | "keepalives" | "events") {
        text.push_str("\n  -T, --transport <PROTOCOL>  Filter by transport. Native supports tcp, quic, websocket, wss and ssh.\n                            frp also supports kcp and virtual.\n");
    }
    if matches!(command.name, "clients" | "quotas" | "pools" | "transports" | "proxies" | "datagrams") {
        text.push_str("  -m, --meta <KEY=VALUE>    Match this resource's frp metadata. Repeat for additional keys.\n");
    }
    if matches!(command.name, "clients" | "proxies" | "connections") {
        text.push_str("      --comp, --compression Show effective native compression policy by mapping or flow.\n");
    }
    if matches!(command.name, "proxies" | "connections") {
        text.push_str("  -e, --encoded             Show frp work bytes after compression and encryption, excluding\n                            outer transport. Connections show live streams (deduplicate UDP\n                            by WORK). Proxies show closed streams for this registration.\n");
        text.push_str("  -b, --backend             Show client-reported backend, result and Unix time.\n                            frp UDP/SUDP share one result per work stream. datagram_sent confirms\n                            the first local send only. TCP results apply to each connection.\n                            A dash means unknown. Reports are opt-in on both peers.\n                            Native TCP and UDP require mTLS, accept_backend_reports on the\n                            gateway and report_backend on the service. For UDP, connected\n                            identifies the socket destination per source, not delivery.\n");
        text.push_str("  -s, --session <ID>        Match the SESSION column from 'rfrps client' (JSON: run_id).\n");
    }
    if matches!(command.name, "proxies" | "connections" | "events") {
        text.push_str("  -t, --type <TYPE>         tcp, udp, http, https or tcpmux. Native private services use ptcp, pudp or vnet.\n                            frp private services use stcp, sudp or xtcp.\n");
        if command.name == "events" {
            text.push_str("                            Select registrations and withdrawals. Use -T separately for session events.\n");
        }
    }
    if command.name == "plugins" {
        text.push_str("  -n, --name <NAME>         Select all subscriptions with this exact plugin name.\n      --op <OP>             Login, NewProxy, CloseProxy, Ping, NewWorkConn or NewUserConn.\n      --after <ID>          Continue from next_after in this gateway instance.\n");
    } else if command.name == "users" {
        text.push_str("  -u, --user <NAME>         Match a named account. Use --user= for global access.\n");
        text.push_str("                            Effective ports exclude reserved control and management ports.\n                            At most 64 ranges are shown. See allow_ports_truncated in JSON.\n");
    } else if command.resource {
        text.push_str("      --client <ID>         Match the full CLIENT column from 'rfrps client' (JSON: client_id).\n");
        text.push_str("  -u, --user <NAME>         Match a named account, SSH user or frp login user exactly.\n                            Use --user= for global access in native mode or an empty frp user.\n");
        text.push_str("      --after <ID>          Continue after this numeric cursor (JSON: next_after).\n");
    }
    if matches!(command.name, "clients" | "pools" | "quotas" | "transports" | "proxies" | "datagrams" | "connections") {
        text.push_str("      --snapshot            Include instance, revision, sample time and next_cursor.\n      --cursor <TOKEN>      Continue with the same filters. Restart if the list changed.\n                            Do not combine with --after.\n");
    }
    text.push_str("      --admin-socket <PATH> Query the selected local instance.\n  -j, --json                Print the JSON response.\n  -o, --output json         Print JSON for scripts. Default output is human-readable.\n  -h, --help                Show help.\n");
    text.push_str(&format!("\nExample:\n  rfrps {}", command.example));
    if matches!(command.name, "proxies" | "connections" | "events") {
        let alias = command.aliases.last().copied().unwrap_or(command.name);
        text.push_str(&format!("\n  rfrps {alias} -u team.east -l app.v1"));
    }
    if command.name == "connections" {
        text.push_str("\n  rfrps conn -p 6000\n  rfrps conn -p 6000 -w -j\n  rfrps get connections --port 8080 -t http\n\n  PORT is the assigned gateway port, including shared HTTP/HTTPS/TCPMUX ports.\n  Private mappings have no public port. Use 'conn 6000' for a proxy named 6000.");
        text.push_str("\n  rfrps conn --comp\n  POLICY is captured when the flow opens. For private flows PATH shows direct or relay.\n  A direct flow uses ACCESS. A relay uses ACCESS and PROVIDER on separate legs.");
        text.push_str("\n  rfrps conn -M 42\n  rfrps conn -w\n  rfrps get connections --withdrawn --client nas -j\n\n  Reusing a proxy name or port keeps the original MAPPING ID on existing flows.\n  Use 'rfrps ev -M 42' to check registration and withdrawal history.");
    }
    if command.name == "events" { text.push_str("\n  rfrps ev -M 42\n  rfrps ev -T quic"); }
    if command.name == "datagrams" {
        text.push_str("\n  rfrps get udp --client edge\n  rfrps udp -u east -l dns -j\n  rfrps conn -t udp\n\nNative UDP\n  Each source address and port uses a separate work stream. Limit 128 per\n  mapping, also subject to the session flow limit. Idle timeout 30 seconds.\n  Packet size up to 65507 bytes. DROPPED counts admission and queue drops.\n\nPublic UDP in frp mode\n  SOURCES counts live source addresses and ports. LIMIT is rfrpMaxUdpSourcesPerProxy\n  (default 128). SESSION LIMIT is rfrpMaxUdpSourcesPerClient, shared across mappings.\n  A dash means no additional session cap. PACKET(B) includes the wire size limit.\n  DROPPED counts datagrams discarded at this gateway. See udp.drops in JSON for\n  individual reasons. EXPIRED counts sources idle for 30 seconds. Counters reset\n  on re-registration. Use 'rfrps quota -j' for session totals and 'rfrps status -j'\n  for gateway totals. SUDP is excluded.");
    }
    if command.name == "plugins" {
        text.push_str("\n  rfrps pl policy -j\n  rfrps get plugins --op closeproxy\n\n  # is the configuration position. ACTIVE includes waiting callbacks.\n  CHANGED is a subset of OK. REJECT, FAIL, TIMEOUT, BUSY and CANCEL are\n  separate outcomes. LAST(ms) is the most recent duration. PROBLEM keeps\n  the last non-success result. CloseProxy backlog counts are gateway-wide.");
    } else if command.name == "proxies" {
        text.push_str("\n  rfrps udp 6000 -j    Show source limits and drops for a public UDP mapping.");
        text.push_str("\n  rfrps proxy --client nas --comp    List native mappings and their compression policies.");
        text.push_str("\n  rfrps proxy -t xtcp -j\n\nXTCP feedback:\n  ATTEMPTS counts plans sent to both peers. OK and FAILED count provider reports.\n  LAST, PROTO and MS show the last reported result, protocol and time from plan\n  to report. MODE and INDEX identify the NAT strategy. JSON includes xtcp_feedback per mapping.");
    } else if command.name == "keepalives" {
        text.push_str("\n  rfrps ka -T kcp\n  rfrps get keepalives --client nas -j\n\nYamux keepalive (frp mode)\n  EVERY(s) is the probe interval. SENT counts complete gateway probes and\n  ACK counts matching replies. AGE(ms) is time since the last reply.\n  PENDING(ms) is the age of an outstanding probe. A dash means none.\n  Only yamux sessions appear. QUIC and independent connections are omitted.\n  Use 'rfrps hb' for application heartbeats and 'rfrps ev' for timeouts.");
    } else if command.name == "heartbeats" {
        text.push_str("\n  rfrps hb -u office\n  rfrps get hb nas -T tcp -j\n\nNative control sessions\n  EVERY(s) is the gateway Ping interval. SENT counts completed Ping writes.\n  PONG counts replies on the control stream. PONG AGE(ms) measures time since\n  the last Pong. CTRL AGE(ms) covers all complete inbound control messages.\n  LIMIT(s) and LEFT(ms) are the control read deadline and its remaining budget.\n  A dash means no sample or no read in progress. SSH and pool probes are excluded.\n");
        text.push_str("\n  rfrps hb -T kcp\n  rfrps get heartbeats --client nas -j\n\nApplication heartbeats (frp mode)\n  AGE(ms) measures time since the last accepted Ping. A dash means none.\n  LIMIT(s) is the gateway timeout, or off when disabled. LEFT(ms) is the\n  remaining budget since monitoring began or the last accepted Ping.\n  Rejected Pings do not refresh it. Counters reset on a new session.\n  Use 'rfrps ev nas' to check for a heartbeat_timeout disconnect.");
    } else if command.name == "transports" {
        text.push_str("\n  rfrps ts -T tcp\n  rfrps get transports --client nas -j\n\nControl sessions\n  TRANSPORT is the protocol observed at this gateway. TLS shows transport\n  encryption, MUX shows stream multiplexing and WIRE shows the native\n  or frp wire version. The JSON response uses the same fields as client -j.");
    } else if command.name == "registrations" {
        text.push_str("\n  rfrps reg nas -u east\n  rfrps get registrations -T tcp -j\n\nProxy registration decisions\n  ACCEPTED and REJECTED count NewProxy decisions, including retries.\n  WITHDRAWN counts active mappings removed by CloseProxy. The last rejection\n  stays visible until the session ends. Use 'rfrps quota' for current usage.\n  SSH sessions have no frp control channel and are omitted.");
    } else if command.name == "ssh-keys" {
        text.push_str("\n  rfrps ssh ssh:studio\n  rfrps get ssh-keys -u studio -j\n  rfrps ts -T ssh\n\nNative SSH forwarding\n  Configure [ssh] and [[ssh.users]] on the gateway. Only public keys can log in.\n  ssh -NT -o ExitOnForwardFailure=yes -p 2222 -R 6000:127.0.0.1:8080 studio@gateway.example.net\n  Bind defaults to gateway loopback. Use -R 0:127.0.0.1:8080 for an allowed free port >= 1024.\n  For [ssh.users.services] site = 10080, use -R 10080:127.0.0.1:8080.\n  Select the public listener in [[routes]] with client = \"ssh:studio\" and service = \"site\".\n  The service number opens no listener. Private PTCP supports auto or relay only.\n  Shell, command execution and local forwarding are disabled.\n\nfrp SSH gateway\n  Connect as v0. With authorizedKeysFile configured, only public keys can log in.\n  Otherwise enter the frp token at the SSH password prompt after checking the host key.\n  Remove -t and --token from proxy commands.\n\nFingerprints\n  Compare the host key with ssh-keygen -lf on a trusted public key.\n  Client fingerprints identify keys used at login. In frp mode, token sessions\n  have no client key and active keys may have left authorizedKeysFile.\n  RSA signatures are shown as rsa-sha2 without the individual digest size.");
    } else if command.name == "quotas" {
        text.push_str("\n  rfrps quota -u office\n  rfrps get quotas nas -j\n\nNative usage\n  REGISTERED includes ACTIVE and SUSPENDED services. LIMIT is the per-session\n  service cap. CONNECTIONS counts live flows, including UDP source associations.\n  The gateway session total excludes SSH and stays global when filtering results.\n  For allowed public ports use 'rfrps users'. For UDP sources use 'rfrps udp'.\n");
        text.push_str("\n  rfrps udp --client nas -j\n  In frp mode UDP source usage appears when rfrpMaxUdpSourcesPerClient is set.\n  Use -j for per-session UDP drops and expired sources.");
        text.push_str("\n  rfrps quota nas -u east\n  rfrps get quotas --transport tcp -j\n\nRegistration limits (frp mode)\n  PROXIES includes all registered mappings in this session. PROXY LIMIT\n  is rfrpMaxProxiesPerClient, which defaults to the gateway limit.\n  PORTS USED counts TCP and UDP registrations. PORT LIMIT is maxPortsPerClient.\n  Gateway totals use all sessions, even when filtering or paging results.\n  JSON matches client -j. Use rfrps info -j for rfrpMaxProxies.");
    } else if matches!(command.name, "clients" | "pools") {
        if command.name == "clients" {
            text.push_str("\n  rfrps client nas --comp\n  Show one row per mapping with the effective policy (off, auto or on).\n  Uses proxy filters and pagination. JSON matches 'rfrps proxy --client nas -j'.");
        }
        text.push_str("\n  rfrps client nas\n  rfrps get pools --client nas -j\n\nWork connections\n  TARGET is the negotiated pool size. IDLE is the number ready to use.\n  HITS counts assignments to prewarmed connections. ON DEMAND counts requests\n  with no idle connection available. Both counters reset on a new session.\n  The pool command shows these counters in both modes. JSON matches client -j.\n  In frp mode, rejected_work_connections counts rejected work registrations.\n  stale_work_connections counts idle connections discarded at assignment.");
        if command.name == "pools" {
            text.push_str("\n  Native MODE shows auto or fixed. Automatic targets grow up to LIMIT and shrink after 60s of spare capacity.");
            text.push_str("\n  LIMIT-REV indicates support for 'rfrps reload pool' and the current gateway limit revision.");
            text.push_str("\n  rfrps pool nas -d\n  rfrps get pools --details --client nas -j\n  REQUEST is the count received by this gateway. LIMIT caps TARGET, not IDLE.\n  A dash means no request was observed or the field does not apply.\n  DYNAMIC indicates native pool reload support. REVISION starts at zero for each\n  session. PENDING is true until the client acknowledges a resize. JSON adds\n  pool_policy to the client row. Choose either --details or --wait.");
            text.push_str("\n  rfrps pool -w\n  rfrps get pools --wait --client nas -j\n  WAITING counts outstanding on-demand requests. SERVED counts successful\n  allocations after a miss. TIMEOUT and CANCELLED count expired or withdrawn\n  requests. Native BACKEND FAILED counts negative work replies. Prewarmed\n  connections bypass this queue. Counters reset at login. SSH shows dashes.");
        }
    } else if command.name == "connections" {
        text.push_str("\n  rfrps conn nas-ssh -j\n  rfrps conn -t udp\n  rfrps conn -t http\n\nHTTP connections\n  HTTP shows the visitor protocol. KIND is request, upgrade, connect or websocket.\n  websocket is HTTP/2 Extended CONNECT when rfrpH2WebSocket is enabled.\n  rfrpVhostTLS enables HTTPS/WSS on the HTTP mappings, separate from HTTPS passthrough.\n  CONNECT includes the forwarded request headers and backend response.\n  JSON includes http_version and http_kind for HTTP flows.\n\nLive traffic\n  UP(B) counts bytes toward the agent, DOWN(B) toward the visitor.\n  UDP counts payload per source. HTTP counts backend messages, HTTPS counts\n  TLS records. TCPMUX includes CONNECT only in passthrough mode. SUDP counts\n  provider frames including keepalives. JSON uses sent_plain/received_plain\n  for stream and UDP payload counts, sent_framed/received_framed for SUDP,\n  and both pairs for native TCP. A dash means unavailable.");
    } else if command.name == "events" {
        text.push_str("\n  rfrps get events --client nas\n  rfrps ev -L 12 -j\n\nRecent events\n  Shows connected, disconnected, registered and withdrawn events. RESOURCE is\n  the original client or proxy record ID. For frp disconnects REASON can show\n  heartbeat_timeout (missing Ping) or session_replaced (a new authenticated\n  login took over the same run ID), yamux_write_timeout (probe write) or\n  yamux_ack_timeout (no matching reply). Use --after with next_after to read\n  older events. This gateway keeps up to 1024 events and 1 MiB of identity text\n  in memory. Restarting the gateway clears the history.");
    } else if command.name == "certificates" {
        text.push_str("\n  rfrps cert nas\n  rfrps cert --clients\n  rfrps get cert --expires-in 14 -j\n\nTLS identities\n  Without a selector, show transport, web, metrics and configured vhost TLS certificates.\n  Client queries use each live control session's TLS peer leaf. A dash or JSON\n  null means no client certificate was observed. Times are UTC. Expiry filters\n  exclude absent or unknown dates. A valid date range alone does not verify trust or hostnames.");
    } else if matches!(command.name, "status" | "info") {
        text.push_str("\n\nNative operations\n  rfrps hb             Check control activity and remaining read time.\n  rfrps pool -w        Inspect on-demand work requests.\n  rfrps quota          Compare active and suspended mappings by client.");
        text.push_str("\n\nPort usage (frp mode)\n  port_usage counts TCP and UDP listeners separately. Shared TCP groups count once.\n  unleased excludes this gateway's leases only. It is null without allowPorts.\n  Other processes may hold unleased ports. Use 'rfrps proxy 6000' to inspect mappings.");
        text.push_str("\n\nExit 3 means the local management endpoint is absent or refused the connection.");
        text.push_str("\n\nLive resources\n  JSON includes instance_id, revisions and sampled_at_unix_ms in status.\n  Use 'rfrps conn --snapshot -j' to start a guarded list.");
        if command.name == "info" {
            text.push_str("\n  Native last_grants_reload shows the last admitted grant write and its phase.\n  A dry run leaves this field unchanged.");
        }
        text.push_str("\n\nNative traffic\n  Totals include live and closed flows. Frame savings compare application and framed bytes per direction.\n  Negative values indicate overhead. No application data is shown as a dash or JSON null.");
    }
    text
}

fn help_flag(arg: &str) -> bool { matches!(arg, "-h" | "--help") }

pub(crate) fn valid_preview_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn reload_help() -> String {
    "Reload native grants, accounts, shared routes, private rules, pool limit, gateway transport TLS or visitor TLS.\n  rfrps reload users [--dry-run | --if-preview <ID>] [OPTIONS]\n  See 'rfrps help reload users' for accounts.\n  rfrps reload routes [--dry-run | --if-preview <ID>] [OPTIONS]\n  See 'rfrps help reload routes' for shared listeners.\n  rfrps reload private [--dry-run | --if-preview <ID>] [OPTIONS]\n  See 'rfrps help reload private' for private access policies.\n  rfrps reload pool [--dry-run | --if-preview <ID>] [OPTIONS]\n  See 'rfrps help reload pool' for the native standby limit.\n\n\
     Usage\n  rfrps reload grants [--dry-run | --if-preview <ID>] [OPTIONS]\n  rfrps reload tls [--dry-run | --if-preview <ID>] [OPTIONS]\n  rfrps reload vhost [--dry-run | --if-preview <ID>] [OPTIONS]\n  Use 'rfrps help reload tls' for transport TLS and 'rfrps help reload vhost' for HTTPS visitors.\n\n\
     Change one section at a time. For auth.allow_ports, use 'rfrps reload users --dry-run'.\n\
     Restart rfrps for listen, proxy_bind, transport protocol, TLS paths, log, web or SSH settings.\n\
     This local command can disconnect devices whose grants were removed or changed.\n\
     With dynamic_ports = true on the native client, port changes suspend or resume individual mappings.\n\
     The gateway validates its configured file before applying the grant list.\n\
     If the apply reply is lost, check grantsRevision and authorizedAgents in rfrps info -j.\n\n\
     Options\n  --dry-run              Preview changes without applying them or closing sessions.\n  \
     --if-preview <ID>      Apply only if the preview still matches this gateway.\n                         Use the 64 lowercase hex digits in data.previewId.\n  \
     --admin-socket <PATH>  Select the local gateway instance.\n  \
     -j, --json             Print JSON for scripts.\n  \
     -o, --output json      Print JSON for scripts.\n  \
     -h, --help             Show help.\n\n\
     Examples\n  rfrps reload grants --dry-run\n  rfrps reload grants --if-preview <ID>\n  rfrps reload grants -j".into()
}

fn users_help() -> String {
    "Reload global access, named accounts and effective port permissions (aliases user, usr).

Usage
  rfrps reload users [--dry-run | --if-preview <ID>] [--admin-socket <PATH>] [-j]

Edit [auth] for global access or [auth.users.NAME] for a named account.
Set enabled = false to block an account. Rotating a credential or
revoking an account disconnects its sessions. Other accounts stay online.
Web sign-in and frp mode use separate credentials.

  --dry-run           Preview changes and affected sessions without applying.
  --if-preview <ID>   Require the reviewed accounts and affected sessions.
  -j, --json          Print JSON. Check usersRevision in rfrps info -j.

Examples
  rfrps usr office
  rfrps reload users --dry-run -j
  rfrps reload users --if-preview <ID>
  rfrps client -u office".into()
}

fn routes_help() -> String {
    "Reload native [[routes]] on existing listeners (aliases route, rt).

Usage
  rfrps reload routes [--dry-run | --if-preview <ID>] [--admin-socket <PATH>] [-j]

Edit the original gateway file or its fragments. Keep the same set of
ports, protocols and TLS modes. Change hosts, paths, CONNECT targets,
members, weights, balancing, authentication or health policies.
Existing streams continue. New HTTP requests use the updated routes.
Use reload vhost for certificate renewal on an existing site.

  --dry-run           Validate the batch and show up to 64 changes.
  --if-preview <ID>   Apply only the batch reviewed with data.previewId.
  -j, --json          Print JSON. Check routesRevision in rfrps info -j.

Examples
  rfrps reload rt --dry-run -j
  rfrps reload routes --if-preview <ID>
  rfrps proxy --domain app.example.test".into()
}

fn private_help() -> String {
    "Reload native [[private_services]] access rules (alias priv).

Usage
  rfrps reload private [--dry-run | --if-preview <ID>] [--admin-socket <PATH>] [-j]

Edit only the original gateway configuration or its rule fragments.
Revoking a visitor closes its active connections to that service.
Use allow = [] to pause PTCP or PUDP access without removing the rule.
Turning off direct closes direct sessions but keeps relayed traffic.
Deleting a rule blocks access. A connected provider can remain registered.
Keep direct_ports, accounts, grants and SSH assignments unchanged.

  --dry-run           Show rule differences without changing access.
  --if-preview <ID>   Require the policy and gateway revision from data.previewId.
  -j, --json          Print JSON. Check privateRevision in rfrps info -j.

Examples
  rfrps reload priv --dry-run
  rfrps reload private --if-preview <ID>
  rfrps conn -t ptcp".into()
}

fn pool_help() -> String {
    "Reload native gateway transport.pool_count (0..16, default 4).\n\n\
     Usage\n  rfrps reload pool [--dry-run | --if-preview <ID>] [--admin-socket <PATH>] [-j]\n\n\
     Enable dynamic_pool_limit = true at startup on every connected native client.\n\
     Check LIMIT-REV with 'rfrps pool -d'. Each target is capped by the client's request.\n\
     A zero limit keeps on-demand connections available. Active streams keep running.\n\
     Retry after a busy assignment finishes. A client that misses the acknowledgement\n\
     deadline is disconnected. Check poolRevision and last_pool_reload in 'rfrps info -j'.\n\n\
     Options\n  --dry-run              Preview the new limit and aggregate target without applying.\n  \
     --if-preview <ID>      Apply only if the preview still matches. Use data.previewId.\n  \
     --admin-socket <PATH>  Select the local gateway instance.\n  \
     -j, --json             Print JSON for scripts.\n  \
     -o, --output json      Print JSON for scripts.\n  \
     -h, --help             Show help.\n\n\
     Examples\n  rfrps reload pool --dry-run -j\n  rfrps reload pool --if-preview <ID>\n  rfrps pool -d".into()
}

fn vhost_reload_help() -> String {
    "Reload visitor certificates for gateway-terminated HTTPS and secure TCPMUX.\n\n\
     Usage\n  rfrps reload vhost [--dry-run | --if-preview <ID>] [--admin-socket <PATH>] [-j]\n\n\
     Native mode reloads all [[routes]] cert_file and key_file pairs from startup paths.\n\
     A failed check keeps the whole active set. TLS passthrough has no gateway certificate.\n\
     In frp mode re-read rfrpVhostTLS.certFile and keyFile. Keep serverNames and port fixed.\n\
     New handshakes use the replacement. Established connections and transport TLS continue unchanged.\n\
     Check vhostTlsRevision and last_vhost_reload with 'rfrps info -j' if the reply is lost.\n\n\
     Options\n  --dry-run              Check the key, validity and all configured names without applying.\n  \
     --if-preview <ID>      Apply only the reviewed certificate chain using data.previewId.\n  \
     --admin-socket <PATH>  Select the local gateway instance.\n  \
     -j, --json, -o json    Show JSON for scripts.\n  \
     -h, --help             Show help.\n\n\
     Examples\n  rfrps reload vhost --dry-run -j\n  rfrps reload vhost --if-preview <ID>\n  rfrps cert".into()
}

fn tls_reload_help() -> String {
    "Reload the running gateway's transport TLS identity.\n\n\
     Usage\n  rfrps reload tls [--reconnect] [--dry-run | --if-preview <ID>] [OPTIONS]\n\n\
     frp mode requires rfrpGatewayCAFile and transport.tls.certFile/keyFile at startup.\n\
     Re-read the certificate and key only. Keep DNS/IP names and both trust stores unchanged.\n\
     Existing sessions continue. Web, metrics and vhost TLS are independent.\n\n\
     Native mode reads the startup certificate, private key and CA paths. Leaves grants and Web TLS unchanged.\n\
     Removing a trusted client CA disconnects all devices. Stage overlapping trust before switching.\n\
     Native disconnect_on_device_expiry is a startup option. Check disconnectOnDeviceExpiry in info -j.\n\
     Enable auto_reload_tls at startup to accept later-expiring certificates with unchanged names\n\
     and trust roots. See tls_renewal in 'rfrps info -j'. CA changes need manual review.\n\
     Check tlsRevision and last_tls_reload with 'rfrps info -j' if the reply is lost.\n\n\
     Options\n  --dry-run              Show certificate, CA changes and sessions affected.\n  \
     --reconnect            Native only. Disconnect all devices to refresh trust on the next login.\n                         This closes active streams even if files did not change.\n  \
     --if-preview <ID>      Apply only the reviewed change using data.previewId.\n  \
     --admin-socket <PATH>  Select the local gateway instance.\n  \
     -j, --json, -o json    Show JSON for scripts.\n  \
     -h, --help             Show help.\n\n\
     Examples\n  rfrps reload tls --dry-run -j\n  rfrps reload tls --if-preview <ID>\n  rfrps cert".into()
}

fn help(topics: &[String]) -> Result<String> {
    match topics {
        [] => Ok(root_help()),
        [name] if name == "help" => Ok("Show rfrps command help.\n\nUsage:\n  rfrps help [COMMAND [RESOURCE]]\n\nExamples:\n  rfrps help\n  rfrps help get\n  rfrps help get connections\n  rfrps help conn".into()),
        [name] if name == "get" => Ok(get_help()),
        [name] if name == "reload" => Ok(reload_help()),
        [group, name] if group == "reload" && name == "grants" => Ok(reload_help()),
        [group, name] if group == "reload" && name == "tls" => Ok(tls_reload_help()),
        [group, name] if group == "reload" && name == "vhost" => Ok(vhost_reload_help()),
        [group, name] if group == "reload" && matches!(name.as_str(), "users" | "user" | "usr") => Ok(users_help()),
        [group, name] if group == "reload" && matches!(name.as_str(), "routes" | "route" | "rt") => Ok(routes_help()),
        [group, name] if group == "reload" && matches!(name.as_str(), "private" | "priv") => Ok(private_help()),
        [group, name] if group == "reload" && name == "pool" => Ok(pool_help()),
        [name] => lookup(name).map(query_help).with_context(|| format!("unknown help topic '{name}'. Try 'rfrps help'")),
        [group, name] if group == "get" => Ok(query_help(get_resource(name)?)),
        _ => bail!("unknown help path. Try 'rfrps help' or 'rfrps help get'"),
    }
}

fn get_resource(name: &str) -> Result<&'static Command> {
    lookup(name).filter(|c| c.resource)
        .with_context(|| format!("unknown resource '{name}'. Try 'rfrps help get'"))
}

pub fn parse(args: &[String]) -> Result<Action> {
    let Some(first) = args.first() else { return Ok(Action::Print(root_help())); };
    let (command, tail) = match first.as_str() {
        "help" => {
            let end = args.iter().position(|arg| help_flag(arg)).unwrap_or(args.len());
            return Ok(Action::Print(if end == 1 && args.len() > 1 { help(&args[..1])? } else { help(&args[1..end])? }));
        }
        "-v" | "-V" | "--version" => {
            if args.len() != 1 { bail!("--version takes no arguments. Try 'rfrps --help'"); }
            return Ok(Action::Print(format!("rfrps {} (frp compatibility {})", env!("CARGO_PKG_VERSION"), rfrp_config::FRP_TARGET)));
        }
        "reload" => {
            if args.get(1).is_some_and(|arg| help_flag(arg)) {
                return Ok(Action::Print(reload_help()));
            }
            let resource = match args.get(1).map(String::as_str) {
                Some("grants") => "grants",
                Some("tls") => "tls",
                Some("vhost") => "vhost",
                Some("users" | "user" | "usr") => "users",
                Some("routes" | "route" | "rt") => "routes",
                Some("private" | "priv") => "private",
                Some("pool") => "pool",
                _ => bail!("expected 'rfrps reload grants', 'rfrps reload users', 'rfrps reload routes', 'rfrps reload private', 'rfrps reload tls', 'rfrps reload vhost' or 'rfrps reload pool'. Try 'rfrps help reload'"),
            };
            if args[2..].iter().any(|arg| help_flag(arg)) {
                return Ok(Action::Print(help(&args[..2])?));
            }
            // The wire command carries the intent. Even an earlier gateway
            // that ignores unknown flags cannot mistake a preview for a write.
            let mut tail = args[2..].iter();
            let mut request = vec![format!("reload_{resource}")];
            while let Some(arg) = tail.next() {
                if arg == "--dry-run" {
                    if request[0].starts_with("preview_") { bail!("duplicate --dry-run"); }
                    if !request[0].starts_with("reload_") { bail!("--dry-run and --if-preview are mutually exclusive"); }
                    request[0] = format!("preview_{resource}");
                } else if arg == "--if-preview" || arg.starts_with("--if-preview=") {
                    if request[0].starts_with("apply_") { bail!("duplicate --if-preview"); }
                    if !request[0].starts_with("reload_") { bail!("--dry-run and --if-preview are mutually exclusive"); }
                    let id = arg.strip_prefix("--if-preview=")
                        .or_else(|| tail.next().map(String::as_str))
                        .filter(|id| valid_preview_id(id))
                        .context("--if-preview requires 64 lowercase hexadecimal digits")?;
                    request[0] = format!("apply_{resource}_preview");
                    request.insert(1, id.to_owned());
                } else {
                    request.push(arg.clone());
                }
            }
            return Ok(Action::Query(request));
        }
        "get" => {
            let Some(name) = args.get(1) else { return Ok(Action::Print(get_help())); };
            if help_flag(name) { return Ok(Action::Print(get_help())); }
            (get_resource(name)?, &args[2..])
        }
        name if !name.starts_with('-') => {
            let command = lookup(name).with_context(|| format!("unknown command '{name}'. Try 'rfrps help'"))?;
            (command, &args[1..])
        }
        _ => return startup(args),
    };
    if tail.iter().any(|arg| help_flag(arg)) {
        return Ok(Action::Print(query_help(command)));
    }
    let mut normalized = vec![command.name.to_owned()];
    normalized.extend_from_slice(tail);
    Ok(Action::Query(normalized))
}

fn startup(args: &[String]) -> Result<Action> {
    if args.iter().any(|arg| help_flag(arg)) {
        return Ok(Action::Print(root_help()));
    }
    let (mut config, mut mode, mut socket) = (None, None, None);
    let mut args = args.iter();
    while let Some(key) = args.next() {
        let field = match key.as_str() {
            "-c" | "--config" => &mut config,
            "--mode" => &mut mode,
            "--admin-socket" => &mut socket,
            _ => bail!("unknown option '{key}'. Try 'rfrps --help'"),
        };
        if field.is_some() { bail!("duplicate option '{key}'. Try 'rfrps --help'"); }
        let value = args.next().filter(|s| !s.starts_with('-'))
            .with_context(|| format!("missing value for '{key}'. Try 'rfrps --help'"))?;
        *field = Some(value.clone());
    }
    Ok(Action::Serve {
        config: config.context("missing configuration. Try 'rfrps -c launch.toml' or 'rfrps --help'")?.into(),
        mode,
        socket: socket.map(PathBuf::from),
    })
}

#[cfg(test)]
mod grants_tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Action> {
        parse(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn compression_is_read_only_and_per_mapping() {
        for command in ["client", "proxy", "conn"] {
            let Action::Print(help) = parse_args(&["help", command]).unwrap() else { panic!() };
            assert!(help.contains("--comp"));
        }
        for alias in ["comp", "compression"] {
            assert!(parse_args(&["reload", alias]).is_err());
            assert!(parse_args(&["help", "reload", alias]).is_err());
        }
        let Action::Print(help) = parse_args(&["help", "reload"]).unwrap() else { panic!() };
        assert!(!help.contains("reload comp"));
    }

    #[test]
    fn users_use_separate_guarded_requests() {
        let id = "c1".repeat(32);
        for name in ["users","user","usr"] {
            let Action::Query(q) = parse_args(&["get",name,"office","-j"]).unwrap() else { panic!() };
            assert_eq!(q, ["users", "office", "-j"]);
            let Action::Print(help) = parse_args(&["help","reload",name]).unwrap() else { panic!() };
            assert!(help.contains("usersRevision") && help.contains("false"));
            let Action::Query(q) = parse_args(&["reload",name,"--dry-run","-j"]).unwrap() else { panic!() };
            assert_eq!(q, ["preview_users", "-j"]);
            let Action::Query(q) = parse_args(&["reload",name,"--if-preview",&id]).unwrap() else { panic!() };
            assert_eq!(q, ["apply_users_preview",&id]);
        }
    }

    #[test]
    fn routes_help_and_guarded_updates_share_aliases() {
        for name in ["routes","route","rt"] {
            let Action::Print(help) = parse_args(&["help","reload",name]).unwrap() else { panic!() };
            assert!(help.contains("routesRevision") && help.contains("--if-preview"));
            let Action::Query(q) = parse_args(&["reload",name,"--dry-run","-j"]).unwrap() else { panic!() };
            assert_eq!(q, ["preview_routes", "-j"]);
            let id = "ba".repeat(32);
            let Action::Query(q) = parse_args(&["reload",name,"--if-preview",&id]).unwrap() else { panic!() };
            assert_eq!(q, ["apply_routes_preview",&id]);
        }
    }

    #[test]
    fn private_rule_commands_require_explicit_intent() {
        for name in ["private","priv"] {
            let Action::Print(help) = parse_args(&["help","reload",name]).unwrap() else { panic!() };
            assert!(help.contains("privateRevision") && help.contains("Revoking"));
            let Action::Query(q) = parse_args(&["reload",name,"--dry-run","-j"]).unwrap() else { panic!() };
            assert_eq!(q, ["preview_private", "-j"]);
            let id = "ab".repeat(32);
            let Action::Query(q) = parse_args(&["reload",name,"--if-preview",&id]).unwrap() else { panic!() };
            assert_eq!(q, ["apply_private_preview",&id]);
            assert!(parse_args(&["reload",name,"--if-preview",&id,"--dry-run"]).is_err());
        }
    }

    #[test]
    fn tls_reload_is_an_explicit_local_action() {
        let id = "9a".repeat(32);
        for args in [&["help","reload","tls"][..], &["reload","tls","-h"]] {
            let Action::Print(help) = parse_args(args).unwrap() else { panic!() };
            assert!(help.contains("disconnects all devices") && help.contains("--if-preview"));
        }
        for args in [&["reload_tls"][..], &["preview_tls"], &["apply_tls_preview"],
                     &["reload","tls","--dry-run","--if-preview",&id]] {
            assert!(parse_args(args).is_err());
        }
        let Action::Query(command) = parse_args(&["reload","tls","--if-preview",&id,"-j"]).unwrap()
            else { panic!() };
        assert_eq!(command, ["apply_tls_preview", &id, "-j"]);
    }

    #[test]
    fn grants_help_and_reload_are_distinct_from_queries() {
        for args in [
            &["help", "reload"][..], &["help", "reload", "grants"],
            &["reload", "-h"], &["reload", "grants", "--help"],
        ] {
            let Action::Print(help) = parse_args(args).unwrap() else { panic!("missing help") };
            assert!(help.contains("rfrps reload grants") && help.contains("--admin-socket"));
            assert!(help.contains("native") && help.contains("grantsRevision"));
            assert!(help.contains("--dry-run") && help.contains("without applying"));
            assert!(help.contains("--if-preview <ID>") && help.contains("data.previewId"));
        }
        for args in [
            &["reload"][..], &["reload", "clients"], &["reload_grants"],
            &["get", "grants"], &["get", "reload"], &["help", "get", "reload"],
            &["preview_grants"], &["reload", "grants", "--dry-run", "--dry-run"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?}");
        }
        let Action::Query(request) = parse_args(&["reload", "grants", "-j"]).unwrap()
            else { panic!("missing local request") };
        assert_eq!(request, ["reload_grants", "-j"]);
        let Action::Query(preview) = parse_args(&["reload", "grants", "-j", "--dry-run"])
            .unwrap() else { panic!("missing preview") };
        assert_eq!(preview, ["preview_grants", "-j"]);
    }

    #[test]
    fn conditional_reload_uses_a_separate_command_and_rejects_invalid_options() {
        let id = "b9".repeat(32);
        let equals = format!("--if-preview={id}");
        for tail in [
            &["-j", "--if-preview", &id][..], &[&equals, "-j"],
        ] {
            let Action::Query(command) = parse_args(&[&["reload", "grants"][..], tail].concat()).unwrap()
                else { panic!("missing conditional reload") };
            assert_eq!(command, ["apply_grants_preview", id.as_str(), "-j"]);
        }
        for tail in [
            &["--dry-run", &equals][..], &[&equals, "--dry-run"], &[&equals, "--if-preview", &id],
            &["--if-preview", "--dry-run"], &["--if-preview"], &["--if-preview="],
            &["--if-preview", &id[..63]], &["--if-preview", &id.to_uppercase()],
            &["--if-preview", &"g".repeat(64)], &["--if-preview", &"0".repeat(65)],
        ] {
            let Err(err) = parse_args(&[&["reload", "grants"][..], tail].concat())
                else { panic!("invalid conditional reload accepted") };
            assert!(err.to_string().contains("--if-preview") && !err.to_string().contains(&id));
        }
        assert!(parse_args(&["apply_grants_preview", &id]).is_err());
    }
}

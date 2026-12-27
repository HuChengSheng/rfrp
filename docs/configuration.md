# rfrp native configuration reference

[Overview](../README.md) · [简体中文](configuration_zh.md) · [Usage & CLI](usage.md) · [Docker](docker.md) · [Examples](examples/README.md) · [frp compatibility](frp.md)

Configure **`rfrps.toml`** on your public server (gateway) and **`rfrpc.toml`** on your private machine. For zero-config setup, use the two-command [quick start](../README.md#quick-start); to interoperate with official `frps` / `frpc`, see [frp compatibility mode](frp.md).

> This reference covers **v0.3.1** native mode. Run matching versions on both ends (see [Upgrade and rollback](usage.md#upgrade-and-rollback)).

| What you want to configure | Jump to section |
|---|---|
| Minimal example & two-machine setup | [Run the sample pair](#run-the-sample-pair) · [Two hosts](#run-the-example-on-two-hosts) · [Gateway fields](#gateway) · [Client fields](#client) |
| Keys, multi-user accounts & TLS | [Connection Key & TLS](#connection-key-and-tls) · [Tunnel accounts](#tunnel-accounts) · [Custom gateway cert](#your-own-gateway-certificate) · [Device grants (mTLS)](#device-grants) · [OIDC](#native-oidc-and-credential-helpers) |
| TCP & UDP port forwarding | [Services](#services) · [Consecutive ports](#consecutive-port-mappings) · [Auto-assigned ports](#automatic-port-assignment) · [UDP forwarding](#udp-forwarding) |
| Domain routing, HTTPS & load balancing | [Shared HTTP/HTTPS ports](#shared-http-and-https-ports) · [TCPMUX](#shared-tcp-over-connect) · [Load balancing & health checks](#load-balancing-and-health-checks) · [Built-in backends](#built-in-backends) · [Bandwidth limits](#bandwidth-limits) |
| Private access & SSH forwarding | [Private TCP & UDP](#private-tcp-and-udp) · [Virtual network (VNET)](#virtual-network) · [OpenSSH reverse forwarding](#ssh-reverse-forwarding) |
| Transports, proxies & compression | [Transport](#transport) · [TCP multiplexing](#tcp-multiplexing) · [QUIC](#quic) · [WebSocket/WSS](#websocket-and-wss) · [Outbound proxies](#outbound-proxies) · [Compression](#compression) |
| Dynamic mappings, reload & monitoring | [Includes & env vars](#configuration-fragments-and-environment-variables) · [Persistent Store](#persistent-mappings) · [Live reload](#reload) · [Dashboard](#dashboard-and-credentials) · [Prometheus](#prometheus-metrics) · [Logs](#logs) |

---

## Run the sample pair

This local walkthrough binds only `127.0.0.1` so you can test safely on one machine (or run the automated TCP + UDP + Store [local demo script](examples/README.md#run-a-local-demo)). Put both binaries on your `PATH`. These commands download the v0.3.1 templates. For a local checkout, [copy the files from the examples directory](examples/README.md#try-the-starter-config-pair-manually).

```sh
umask 077
mkdir -m 700 rfrp-local && cd rfrp-local || exit 1
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"

# Create one shared Connection Key and validate both files
openssl rand -base64 32 > connection.key
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

Start a local web server, the gateway, and the client in separate terminals:

```sh
# Terminal 1: sample HTTP app on 8080 (skip if you already have one)
mkdir public && printf 'Hello through rfrp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
```

```sh
# Terminal 2: start the gateway
rfrps -c rfrps.toml
```

```sh
# Terminal 3: start the client
rfrpc -c rfrpc.toml
```

```sh
# Terminal 4: test the forwarded port
curl -fsS http://127.0.0.1:6000/
```

### Run the example on two hosts

To deploy across two machines (for example, gateway IP `203.0.113.10`), copy the same `connection.key` securely next to each TOML file and update these fields:

| File | Field | Example value | Purpose |
|---|---|---|---|
| `rfrps.toml` | `listen` | `"0.0.0.0:7443"` | Accept client tunnels on TCP `7443` (open in firewall). |
| `rfrps.toml` | `proxy_bind` | `"0.0.0.0"` | Interface for mapped service ports (`"127.0.0.1"` keeps them local to a reverse proxy on the gateway). |
| `rfrps.toml` | `[auth].allow_ports` | `["6000"]` | Restrict which ports clients can register. |
| `rfrpc.toml` | `server` | `"203.0.113.10:7443"` | Public IP or hostname of your gateway. |
| `rfrpc.toml` | `[[services]].port` | `6000` | Public port on the gateway (equivalent to `listen = ":6000"`). |
| `rfrpc.toml` | `[[services]].target` | `"127.0.0.1:8080"` | Private app address reachable from `rfrpc` (e.g., `"192.168.1.50:8080"`). |

---

## File selection

- Pass `-c <file>` explicitly, or omit `-c` to auto-discover `rfrps` / `rfrpc` with `.toml`, `.yaml`, `.yml`, or `.json` in the current directory. If more than one matches, select one with `-c`.
- **Top-level TOML keys must appear before the first `[table]` header**. Relative paths for keys, certificates, includes, and static files resolve from the **main config file's directory** (log file paths resolve from the working directory).
- Unknown fields are rejected; validate edits offline anytime with `rfrps verify -c rfrps.toml` and `rfrpc verify -c rfrpc.toml`.

| Shared top-level field | Default | Description |
|---|---|---|
| `schema_version` | `1` | Native schema version (always `1`). |
| `mode` | `"native"` | Native protocol; pass `--mode frp` on the CLI to load official frp files directly. |
| `includes` | `[]` | Additional fragment files merged in order (see [Includes & environment variables](#configuration-fragments-and-environment-variables)). |

## Gateway

Templates: [rfrps.toml](examples/rfrps.toml) · [mTLS gateway](examples/mtls/rfrps.toml)

| `rfrps.toml` top-level field | Default | Description |
|---|---|---|
| `listen` | `"0.0.0.0:7443"` | Tunnel listener address for clients (TCP by default, UDP for [QUIC](#quic)). |
| `proxy_bind` | `"0.0.0.0"` | Bind IP for mapped ports (`"127.0.0.1"` restricts mapped ports to local reverse proxies). |
| `direct_ports` | Unset | Two distinct UDP ports (e.g., `[7444, 7445]`) required for [direct PTCP or VNET](#optional-direct-private-tcp). |
| `gateway_ca_file` | Unset | CA bundle verifying the gateway's own leaf cert when separate from client CAs. |
| `auto_reload_tls` | `false` | Automatically pick up renewed gateway TLS certificate files (requires `gateway_ca_file` or `tls.ca_file`). |
| `disconnect_on_device_expiry` | `false` | Disconnect active mTLS sessions immediately when a device certificate expires. |
| `accept_backend_reports` | `false` | Allow mTLS device grants to report private TCP/UDP target addresses to the gateway. |
| `routes` / `port_limits` | `[]` | `[[routes]]` defines [shared HTTP/HTTPS/TCP routing](#shared-http-and-https-ports); `[[port_limits]]` sets [port bandwidth caps](#bandwidth-limits). |
| `private_services` / `grants` | `[]` | `[[private_services]]` sets [private access allowlists](#private-tcp-and-udp); `[[grants]]` configures [standalone device grants](#device-grants). |
| `ssh` / `web` / `metrics` | Disabled | Enable [OpenSSH reverse forwarding](#ssh-reverse-forwarding), [dashboard](#dashboard-and-credentials), or [Prometheus metrics](#prometheus-metrics). |

## Client

Templates: [rfrpc.toml](examples/rfrpc.toml) · [mTLS client](examples/mtls/rfrpc.toml)

| `rfrpc.toml` top-level field | Default | Description |
|---|---|---|
| `server` | Required | Gateway tunnel address, such as `"203.0.113.10:7443"` or `"[::1]:7443"`. |
| `client_id` | Generated for account logins | With `[auth]`, set a stable instance label using 1–64 ASCII letters, digits, `.`, `_` or `-`. Select the account with `auth.name`. Omit `client_id` for standalone mTLS and plaintext SCRAM. These use the device grant name. |
| `server_name` | Host from `server` | Expected certificate DNS/IP name when using a [custom gateway certificate](#your-own-gateway-certificate). |
| `local_status` | `true` | Allow same-user local CLI queries (`rfrpc st`, `rfrpc info`) and [`rfrpc drain/stop`](usage.md#drain-and-stop-a-client). |
| `local_reload` | `false` | Allow [`rfrpc reload`](#reload) for target changes (requires `local_status = true`). |
| `dynamic_services` | `false` | Allow live service additions/removals, port changes, compression updates, and private access reloads. |
| `store_file` | Unset | Persist CLI-managed mappings via [`rfrpc store`](#persistent-mappings) (e.g., `"routes.store"`, requires `dynamic_services`). |
| `dynamic_backends` / `dynamic_pool` | `false` | Allow live reload of built-in backend options or client prewarmed pool count. |
| `dynamic_pool_limit` / `dynamic_ports` | `false` | Accept live gateway pool-limit updates / suspend unauthorized fixed ports instead of failing registration. |
| `reload_ca_on_reconnect` / `auto_renew_device` | `false` | Re-read CA file on reconnect / automatically install renewed mTLS device certificates. |
| `services` / `access` | `[]` | `[[services]]` defines up to 64 mappings; `[[access]]` defines up to 64 local private-service listeners. |
| `vnet.address` | Unset | Local TUN virtual IP and prefix for [virtual networking](#virtual-network), e.g., `"10.223.189.2/24"`. |

---

## Connection Key and TLS

**Most deployments can use Token authentication and automatic TLS 1.3 certificates.** Configure `[auth]` on both ends and omit `[tls]`. The gateway generates and renews its certificate automatically.

| Scheme | When to use | Gateway | Client |
|---|---|---|---|
| **Token + automatic TLS (recommended)** | Single or general setup | `[auth]` (or `[auth.users.<name>]`) token, omit `[tls]` | `[auth]` with the same token (add `name` for named accounts) |
| **Token + [custom certificate](#your-own-gateway-certificate)** | Verify the gateway name against a trusted CA | `[auth]` + `[tls]` (`mode = "file"`) | `[auth]` + `[tls]` (`ca_file` or `use_system_ca`) |
| **[Named tunnel accounts](#tunnel-accounts)** | Per-client keys & port limits | `[auth.users.<name>]` token and `allow_ports` | `[auth]` with `name = "<name>"` and its token |
| **[OIDC](#native-oidc-and-credential-helpers)** | Enterprise identity provider | `[auth.oidc]` + `[auth.users.<name>]` + `[tls]` | `[auth]` (`method = "oidc"`) + `[tls]` |
| **[Standalone mTLS grants](#device-grants)** | Offline certificate issuance | `[tls]` + `[[grants]]` (omit `[auth]`) | `[tls]` client cert/key and gateway CA |

Common `[auth]` settings (choose one token source: `token_file` recommended, `token_env`, inline `token`, or `token_command`):

- `auth.token_file = "connection.key"` reads a single UTF-8 line. Use at least 16 characters and at most 512 bytes. All digits, repeated patterns, control characters and leading or trailing whitespace are rejected. Generate the key with `openssl rand -base64 32 > connection.key` and keep any trailing `=`. Prefer mode `0600` (see [Docker mounted files](docker.md#mounted-files)).
- `auth.allow_ports = ["6000", "6010-6015"]` (gateway only): Allowed public ports (defaults to `["1024-65535"]`; `[]` blocks all public ports).

### Your own gateway certificate

To verify the gateway against your own certificate or CA, add `[tls]` on both ends:

```toml
# rfrps.toml
[tls]
mode = "file"
cert_file = "gateway.crt"
key_file = "gateway.key"
```

```toml
# rfrpc.toml (set top-level server_name = "gateway.example.net" if dialing by IP)
[tls]
mode = "file"
ca_file = "issuer.pem"      # Or use_system_ca = true for public CAs
```

### Tunnel accounts

Give each account a separate key and port range. A client sets `auth.name` for a named login. Omitting it requests global access. `client_id` only identifies the instance. The gateway permits the intersection of the global and account port lists.

**To allow only named accounts**, set `enabled = false` under the existing `[auth]` table. This disables global login while keeping the global port ceiling. First-run setup writes an inline `token`. Removing only `token_file` can leave `token`, `token_env` or `token_command` active. In a fresh file you can also omit all global credentials and the global method, leaving the port ceiling and named accounts.

Generate two independent keys in a private directory. Keep both on the gateway and transfer only the corresponding key to each client. Replace the existing authentication section to avoid duplicate tables.

```sh
umask 077
openssl rand -base64 32 > office.token
openssl rand -base64 32 > home.token
```

```toml
# rfrps.toml
[auth]
enabled = false                 # Disable global login, keep named accounts
allow_ports = ["6000-6999"]

[auth.users.office]
token_file = "office.token"
allow_ports = ["6000-6099"]     # Effective ports = intersection with global allow_ports

[auth.users.home]
token_file = "home.token"
allow_ports = []                # Can log in for private access, cannot open public ports
```

```toml
# office client's rfrpc.toml
[auth]
name = "office"                 # Required to select [auth.users.office]
method = "token"
token_file = "office.token"
```

Use `rfrps usr office` to check the effective ports. Preview changes, then replace `PREVIEW_ID` with the returned `data.previewId`. Disabling an account or rotating its credential disconnects its old sessions.

```sh
rfrps reload users --dry-run -j
rfrps reload users --if-preview PREVIEW_ID
```

### Mixed token and mTLS example

The [accounts templates](examples/accounts/) use mTLS for office and a token for home. Both map a local app on port 8080, through gateway ports 6000 and 7000 respectively. Run from the repository root with both binaries on your `PATH`.

```sh
umask 077
mkdir -m 700 ../rfrp-accounts && cp docs/examples/accounts/*.toml ../rfrp-accounts/ && cd ../rfrp-accounts || exit 1
rfrps id init --server-name gateway.example.net --out issuer
rfrpc id req --name office --out device
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --user --name office --ca issuer --csr device/agent.csr --csr-sha256 "$digest" --ports 6000 --out issued

# Match the filenames in the three templates.
cp issuer/gateway.pem server.crt
cp issuer/gateway-key.pem server.key
cp issuer/ca.pem ca.crt
cp issued/agent.pem office.crt
cp device/agent-key.pem office.key
openssl rand -base64 32 > home.token
rfrps verify -c rfrps.toml
rfrpc verify -c office.toml
rfrpc verify -c home.toml
```

In three terminals in that directory, run `rfrps -c rfrps.toml`, `rfrpc -c office.toml` and `rfrpc -c home.toml`. The template already defines office. Leave `issued/grant.toml` out of this configuration.

For separate hosts, create the key and CSR on the device and confirm the CSR SHA-256 directly with the device before signing. Keep `issuer/ca-key.pem` on the offline issuer. The gateway needs `server.crt`, `server.key`, `ca.crt`, `office.crt` and `home.token`. Give office only `ca.crt`, `office.crt` and its own `office.key`. Give home only `ca.crt` and `home.token`.

For online renewal, retain the original CSR and the single-account grant. See `rfrps id renew-device --help`. Enable `auto_renew_device = true` on the client with a trusted `tls.ca_file` and a writable device certificate directory. Apply the renewed account on the gateway with `rfrps reload users`.

### Native OIDC and credential helpers

To authenticate against an HTTPS OIDC provider (templates in [`docs/examples/oidc/`](examples/oidc/)), enable `tls.mode = "file"` on both ends:

- **Gateway `rfrps.toml`**: Configure `[auth.oidc]` (`issuer`, `audience`, optional `ca_file`) and set `method = "oidc"` plus `subject = "<JWT sub>"` under `[auth.users.<name>]`.
- **Client `rfrpc.toml`**: Set `auth.name` and `auth.method = "oidc"`, and supply a signed JWT access token (`typ` `at+jwt`) under `[auth.oidc]` via `token_file`, `token_endpoint` + `client_id` + `client_secret_file`, or `token_command`.
- **External credential helper (`token_command`)**: Pass an absolute executable path and args array (e.g., `["/usr/local/bin/get-token", "arg"]`) and explicitly enable `--allow-unsafe=TokenSourceExec` on both startup and `verify` (disabled in embedded SDKs).

## Device grants

From the repository root, copy the [standalone mTLS templates](examples/mtls/) into a new directory. These files use `[tls]` and `[[grants]]`. Omit `[auth]` on both ends and `client_id` on the client.

```sh
umask 077
mkdir -m 700 ../rfrp-device && cp docs/examples/mtls/*.toml ../rfrp-device/ && cd ../rfrp-device || exit 1
rfrps id init --server-name edge.test --out issuer
rfrpc id req --name studio --out device
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --name studio --ca issuer --csr device/agent.csr --csr-sha256 "$digest" --ports 6000 --out issued
# Gateway files. Append the grant once to the fresh template.
cp issuer/gateway.pem issuer/gateway-key.pem issuer/ca.pem .
cat issued/grant.toml >> rfrps.toml
# Client files. Both peers use the same ca.pem in this local demo.
cp issued/agent.pem device/agent-key.pem .
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

For separate hosts, keep `gateway.pem`, `gateway-key.pem` and `ca.pem` on the gateway. The device needs `agent.pem`, `agent-key.pem` and `ca.pem`. Generate the CSR on the device and verify its digest independently before signing. Keep the CA private key offline. Preview grant changes with `rfrps reload grants --dry-run -j` and apply with `--if-preview`. For renewal see `rfrps id renew-device --help`.

### Plaintext SCRAM

Use this only on a network with separate encryption. SCRAM authenticates the peers but leaves payloads in plaintext. Start in a fresh private directory. Omit `[auth]` and `[tls]` on both ends and omit `client_id` on the client.

```sh
umask 077
rfrps id scram --name studio --ports 6000 --out credentials
cp credentials/verifier.json .
cp credentials/password.txt .
cat > rfrps.toml <<'EOF'
listen = "127.0.0.1:7443"
proxy_bind = "127.0.0.1"
[transport]
protocol = "tcp"
encryption = "off"
EOF
cat credentials/grant.toml >> rfrps.toml
cat > rfrpc.toml <<'EOF'
server = "127.0.0.1:7443"
[transport]
protocol = "tcp"
encryption = "off"
[scram]
username = "studio"
password_file = "password.txt"
[[services]]
name = "web"
port = 6000
target = "127.0.0.1:8080"
EOF
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

Append only `grant.toml` to the gateway TOML. Keep `verifier.json` separate at the path named by `verifier_file`, relative to the gateway configuration. For separate hosts, deliver `password.txt` only to the client.

---

## Services

Add one `[[services]]` block in `rfrpc.toml` per port mapping:

```toml
[[services]]
name = "web"
type = "tcp"                # Default "tcp"; also "udp", "http", "https", "tcpmux", "ptcp", "pudp", "vnet"
port = 6000                 # Gateway port (or `listen = ":6000"`, choose one)
target = "127.0.0.1:8080"   # Local or LAN backend dialed by rfrpc
```

| Common `[[services]]` field | Default | Description |
|---|---|---|
| `name` | Required | Unique name within the client (inspect with `rfrpc st <name>`). |
| `type` | `"tcp"` | `"tcp"` / `"udp"` bind dedicated ports; `"http"` / `"https"` / `"tcpmux"` pair with gateway `[[routes]]`; `"ptcp"` / `"pudp"` / `"vnet"` are private. |
| `port` (or `listen`) | Required (omit for private) | `1–65535`, or `0` (`":0"`) for automatic assignment. TCP and UDP can share the same port number. |
| `target` | Required (omit for files/forward/VNET) | `host:port`, `http://host:port`, `https://host:port`, or `unix:/path`. |
| `compression` | Inherits `[transport]` | `"auto"`, `"on"`, or `"off"` (see [Compression](#compression)). |
| `multiplex` | Inherits `transport.multiplex` | Override [TCP multiplexing](#tcp-multiplexing) for this service only. |
| `bandwidth_limit` | Unlimited | Per-service bidirectional cap, e.g., `"2 MiB/s"` (see [Bandwidth limits](#bandwidth-limits)). |
| `proxy_protocol` | Off | `"v1"` or `"v2"` (UDP supports `"v2"` only) to forward visitor IPs (see [Forwarding source addresses](#forwarding-source-addresses)). |
| `cert_file` / `key_file` / `ca_file` | Unset | Terminate visitor TLS on the client, or verify `https://` backends with a custom CA. |

### Consecutive port mappings

Use `count` to map a contiguous block of TCP or UDP ports (allow `"6000-6002"` on the gateway first):

```toml
[[services]]
name = "worker"
type = "tcp"
port = 6000
count = 3                   # Expands to 6000->8000, 6001->8001, 6002->8002
target = "127.0.0.1:8000"
```

### Automatic port assignment

Set `port = 0` (or `listen = ":0"`) to let the gateway pick a free port from `allow_ports`, then check the assigned port with `rfrpc st` or `rfrps proxies` (in Docker, narrow `allow_ports` to ports published via `-p`):

```toml
[[services]]
name = "preview"
port = 0
target = "127.0.0.1:8080"
```

### UDP forwarding

Set `type = "udp"` to forward UDP datagrams (the tunnel itself can stay on default TCP `7443`; remember to open the service UDP port in your firewall and Docker `-p 6000:6000/udp`):

```toml
[[services]]
name = "dns-or-game"
type = "udp"
port = 6000
target = "192.168.1.50:5000"
```

- Datagrams can carry up to 65,507 bytes. Idle associations expire after 30 seconds. On v0.3.1, multi-IP gateways use the receiving IP for replies when the OS supplies packet information. If the gateway warns that this is unavailable, bind `proxy_bind` to a specific local IP.
- Optional queue caps can be set under `[transport.udp]` (`source_packets = 16`, `source_bytes = 131072`) plus `[transport.udp.mapping]` / `[transport.udp.session]` (`max_sources`, `max_queued_packets`, `max_queued_bytes`) on the gateway (for public UDP) or access client (for PUDP). Check `rfrps udp -j` for drop counters.

---

## Shared HTTP and HTTPS ports

Define `[[routes]]` on the gateway and matching `http` or `https` services on clients. The example uses 6000. Ports 80 and 443 fall outside the default `1024–65535` range. Explicitly permit the required ports in the global and applicable account allowlists, check that the process can bind them and review any warnings from `verify`.

```toml
# rfrps.toml (ensure allow_ports includes 6000)
[[routes]]
type = "http"
port = 6000
host = "app.example.test"   # Exact hostname or single-level wildcard *.example.test
path = "/"                  # Optional prefix, defaults to "/" (longest segment prefix wins)
client = "studio"           # Use user = "office" for named tunnel accounts
service = "web"
```

```toml
# rfrpc.toml (with top-level client_id = "studio")
[[services]]
name = "web"
type = "http"
port = 6000
target = "http://127.0.0.1:8080"
```

**Three ways to handle HTTPS:**

| Mode | Gateway `[[routes]]` | Client `[[services]]` |
|---|---|---|
| **Terminate HTTPS on gateway** (supports `path` routing, HTTP/2, `basic_auth`) | `type = "https"` with `cert_file` & `key_file` | `type = "https"`, `target = "http://127.0.0.1:8080"` |
| **SNI passthrough to backend** | `type = "https"`, omit cert fields | `type = "https"`, `target = "127.0.0.1:8443"` (no `http://` scheme) |
| **SNI passthrough, terminate on client** | `type = "https"`, omit cert fields | `type = "https"` with `cert_file` & `key_file`, `target = "http://127.0.0.1:8080"` |

### Reload shared routes online

Update hostnames, paths, replicas, weights, or health checks on existing shared listeners without restarting `rfrps`:

```sh
rfrps verify -c rfrps.toml
rfrps reload routes --dry-run -j
rfrps reload routes --if-preview PREVIEW_ID
```

### Rotate site certificates online

After replacing PEM files in place for gateway-terminated HTTPS or TLS TCPMUX listeners, run `rfrps reload vhost` (or preview with `--dry-run -j` and `--if-preview`). Inspect loaded certificates anytime with `rfrps cert`.

## Shared TCP over CONNECT

Share one gateway port across multiple TCP services via HTTP/1.1 `CONNECT` (`type = "tcpmux"`):

```toml
# rfrps.toml
[[routes]]
type = "tcpmux"
port = 6000
host = "app.example.test"
connect_port = 80
client = "studio"
service = "app"
```

```toml
# rfrpc.toml
[[services]]
name = "app"
type = "tcpmux"
port = 6000
target = "127.0.0.1:8080"
```

## Load balancing and health checks

Distribute traffic across multiple clients with `replicas` in `[[routes]]` and optional health probes:

```toml
[[routes]]
type = "tcp"                # Works for HTTP, HTTPS, and TCPMUX routes as well
port = 6000
client = "studio"
service = "web"
weight = 2
replicas = [{ client = "studio-2", service = "web", weight = 1 }]
balance = "least_conn"      # "round_robin" (HTTP default), "least_conn" (TCP default), or "ip_hash"

# For HTTP / gateway-terminated HTTPS, also set health_path = "/ready" above [routes.health]
[routes.health]
interval_secs = 5
timeout_ms = 3000
failures = 2
successes = 1
```

### Check route health from a client

Run `rfrpc st -H` (or `rfrpc st web -H -j`) on the client to query the gateway's live route-health state (`healthy`, `unhealthy`, `pending`, `mixed`, or `unchecked`).

## Forwarding source addresses

- HTTP and gateway-terminated HTTPS automatically set `X-Forwarded-For`, `X-Forwarded-Host`, and `X-Forwarded-Proto`.
- For raw TCP, HTTPS SNI passthrough, or UDP backends configured to expect **PROXY Protocol**, add `proxy_protocol = "v2"` (or `"v1"` for TCP/passthrough) under `[[services]]`.

## Bandwidth limits

Cap throughput per service on the client or per public port across all clients on the gateway (`B/s`, `KiB/s`, `MiB/s`, `GiB/s`):

```toml
# Inside [[services]] in rfrpc.toml: per-service bidirectional limit
bandwidth_limit = "2 MiB/s"

# At the bottom of rfrps.toml: shared limit for port 6000
[[port_limits]]
port = 6000
bandwidth_limit = "8 MiB/s"
```

## Built-in backends

`rfrpc` includes four built-in backends you can use directly inside `[[services]]`:

### HTTP bridges

Reuse origin HTTP connections, rewrite `Host`, or inject request headers (see [`examples/split/rules/bridge.toml`](examples/split/rules/bridge.toml)):

```toml
[[services]]
name = "web"
port = 6000
target = "http://127.0.0.1:8080"

[services.http]
host_header_rewrite = "app.example.net"
# enable_http2 = true       # Enabled by default when terminating TLS on the client
# backend_http2 = false     # Speak HTTP/2 to the origin
# target_per_request = true # Route new requests on kept-alive connections after reload

[services.http.request_headers]
X-Forwarded-By = "rfrpc"
```

### Static files, forward proxies & Unix sockets

- **Static file server (`[services.files]`)**: Omit `target` and set `root = "public"` (optional `strip_prefix = "docs"`, `list_directory = false`, Basic auth `user` + `password`).
- **Authenticated forward proxy (`[services.forward]`)**: Omit `target` and set `protocol = "http"` (or `"socks5"`), `user` + `password`, `allow_targets = ["127.0.0.1:8080"]`, and `max_connections = 64`.
- **Unix sockets & TLS-to-raw**: Set `target = "unix:echo.sock"` (or `"unix:@echo"` for Linux abstract sockets), or add `cert_file` + `key_file` to a TCP service to terminate visitor TLS on `rfrpc` before dialing a plaintext TCP backend.

---

## Private TCP and UDP

Expose a service only to authorized `rfrpc` peers **without opening any public service port on the gateway** using `ptcp` or `pudp` (full templates in [`docs/examples/private/`](examples/private/)):

1. **Gateway `rfrps.toml`**: Configure [named accounts](#tunnel-accounts) (e.g., `studio` and `laptop`) and authorize access:
   ```toml
   [[private_services]]
   provider = "studio"
   service = "web"
   type = "ptcp"            # Or "pudp"
   allow = ["laptop"]
   ```
2. **Provider `rfrpc.toml` (`studio`)**: Add `[[services]]` with `name = "web"`, `type = "ptcp"`, and `target = "127.0.0.1:8080"` (omit `port`).
3. **Access `rfrpc.toml` (`laptop`)**: Bind a local loopback listener:
   ```toml
   [[access]]
   type = "ptcp"
   provider = "studio"
   service = "web"
   bind = "127.0.0.1:16000"
   ```
   Callers on `laptop` connect to `http://127.0.0.1:16000/` to reach `studio`'s `8080` app.

An `[[access]]` entry selects a service using `provider`, `service` and `type`. Put `name` only in the provider’s `[[services]]`. For [PUDP](examples/private/access.toml), select `pudp` on all three peers and test with a UDP client and backend. PUDP uses relay only. Omit `direct` and `path`, or set `path = "relay"` on the access client.

### Reload gateway private rules

Edit `[[private_services]]` and run `rfrps reload private --dry-run -j` followed by `rfrps reload private --if-preview PREVIEW_ID` to grant or revoke private access live.

### Reload private access listeners

With `local_reload = true` and `dynamic_services = true` on the access client, edit `[[access]]` and run `rfrpc reload -c access.toml` to update local listeners without restarting.

### Optional direct private TCP

By default, private traffic relays through the gateway. To let `ptcp` (or `vnet`) attempt peer-to-peer direct links first and fall back to relay automatically (no external STUN server needed):

- On the gateway, set top-level `direct_ports = [7444, 7445]` (open both UDP ports) and `direct = true` on the `[[private_services]]` rule.
- On the provider, set `direct = true` on the `[[services]]` entry.
- On the access client, keep `path = "auto"` (or set `"direct"` to forbid relay, or `"relay"` to skip probing). Check `access[].routing.last_path` in `rfrpc info -j`.

## Virtual network

On Linux clients (with `/dev/net/tun` and `NET_ADMIN`), `type = "vnet"` creates an encrypted point-to-point TUN link (MTU `1420`; templates in [`docs/examples/vnet/`](examples/vnet/)):

- **Gateway**: Add a `[[private_services]]` rule with `type = "vnet"` and a single peer in `allow`.
- **Provider**: Set `address = "10.223.189.1/24"` under `[vnet]`, and `type = "vnet"` + `peer = "10.223.189.2"` under `[[services]]`.
- **Access client**: Set `address = "10.223.189.2/24"` under `[vnet]`, and `type = "vnet"` + `provider`, `service`, and `peer = "10.223.189.1"` under `[[access]]`.

## SSH reverse forwarding

When you do not want to install `rfrpc` on a private host, enable `[ssh]` on `rfrps` so standard OpenSSH clients can publish reverse TCP tunnels with public-key authentication (shell, command execution, and password login are disabled; templates in [`docs/examples/ssh/`](examples/ssh/)):

```sh
# Forward gateway port 6000 -> local 8080 using standard OpenSSH
ssh -NT -i ./studio -p 2222 -o ExitOnForwardFailure=yes -R 6000:127.0.0.1:8080 studio@203.0.113.10
```

On first use, check the host fingerprint against `rfrps ssh` on the gateway. In source builds after v0.3.1, `-R 0:127.0.0.1:8080` selects the first free entry in `ports` at or above 1024. Request lower ports explicitly and grant the gateway permission to bind them. RSA logins show `rsa-sha2` without distinguishing SHA-256 and SHA-512.

### Shared routes and private access over SSH

Map service names to virtual `-R` numbers in `[ssh.users.services]` (e.g., `site = 10080`, which does not open port `10080` publicly), then route traffic to `ssh:studio` via `[[routes]]` (HTTP/HTTPS/TCPMUX) or `[[private_services]]` (relay-only PTCP).

### SSH settings

| `[ssh]` field | Description |
|---|---|
| `ssh.listen` | TCP bind address and port for OpenSSH clients (e.g., `"0.0.0.0:2222"`). |
| `ssh.host_key_file` | Unencrypted OpenSSH host private key (`ssh-keygen -t ed25519 -N '' -f gateway_ssh_key`). |
| `ssh.users[].name` / `public_key_file` | SSH username and single-key OpenSSH `.pub` file path. |
| `ssh.users[].bind` / `ports` | Bind IP for dedicated TCP ports (defaults to `"127.0.0.1"`) and allowed port list. |
| `ssh.users[].services` | Table mapping service names to virtual `-R` numbers for `[[routes]]` or `[[private_services]]`. |

---

## Transport

`[transport]` configures the tunnel between `rfrpc` and `rfrps` (forwarding UDP apps does not require changing the tunnel transport; see [UDP forwarding](#udp-forwarding)):

| `[transport]` field | Default | Description |
|---|---|---|
| `protocol` | `"tcp"` | Use the same protocol on both ends. Choose `"tcp"`, [`"quic"`](#quic), [`"websocket"` or `"wss"`](#websocket-and-wss). |
| `encryption` | `"required"` | TLS 1.3 by default (`"off"` is allowed only for TCP with [plaintext SCRAM](#plaintext-scram)). |
| `multiplex` | Client `false` / Gateway `true` | Multiplex concurrent streams over one connection (see [TCP multiplexing](#tcp-multiplexing)). |
| `pool_count` | Gateway `4` / Client `"auto"` | Prewarmed idle work connections (see [Work connections](#work-connections)). |
| `compression` | `"auto"` | **Client only**: `"auto"`, `"on"`, or `"off"` (see [Compression](#compression)). |

### Work connections

`transport.pool_count` keeps spare work connections ready to cut first-byte latency: set `0–16` on `rfrps` to cap per-client idle connections (default `4`), and keep `"auto"` (or `0–16`) on `rfrpc`. Inspect idle pools on the gateway with `rfrps pool -d`.

### Codec capacity

Set `--codec-capacity` at startup to cap concurrent compression and decompression jobs. The default `auto` uses eight times the effective worker count. Manual values are clamped to 2–16 times that count. A warning reports any adjustment.

### TCP multiplexing

Set `multiplex = true` under `[transport]` in `rfrpc.toml` for high-rate short connections, or keep `false` for dedicated connections on bulk transfers. In v0.3.x, individual `[[services]]` entries can override `multiplex = true / false`. QUIC and OIDC always multiplex.

### WebSocket and WSS

To traverse HTTP reverse proxies or L4 load balancers, configure `[transport]` on both ends:

- Behind an HTTP/1.1 reverse proxy forwarding `Upgrade`: set `protocol = "websocket"` and matching `websocket_path = "/rfrp"`.
- Direct or L4 TLS passthrough: set `protocol = "wss"` and matching `websocket_path`.

### Outbound proxies

When `rfrpc` must traverse an outbound HTTP CONNECT, HTTPS, or SOCKS5 proxy (1–4 chained hops; not supported for QUIC), configure **`rfrpc.toml`**:

```toml
[transport]
dial_timeout_ms = 10000
# source_ip = "192.0.2.10"  # Optional local source IP

[transport.proxy]
type = "https"              # "http", "https", or "socks5" (use [[transport.proxy]] for multi-hop)
address = "proxy.example.com:8443"
user = "edge"               # Optional auth (requires single-line password_file)
password_file = "proxy.pass"
# ca_file = "proxy-ca.pem"  # Custom CA for an HTTPS proxy
```

#### Custom DNS and environment proxies

Under `[transport]` on the client, you can also set:

- `dns_server = "192.168.1.1"`: Custom resolver for the gateway or first-hop proxy hostname.
- `proxy_from_env = true`: Read `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` and `NO_PROXY` when no explicit `[transport.proxy]` table is set.

### QUIC

Set `protocol = "quic"` under `[transport]` on both ends, open the **UDP** tunnel port on the gateway firewall (and Docker `-p 7443:7443/udp`), restart both peers, and verify with `rfrps ts -T quic`.

Remove explicit `multiplex = false` and `encryption = "off"` settings on both ends. QUIC requires TLS 1.3 and multiplexing. See [worker selection](usage.md#worker-threads) for `--workers auto`.

### Compression

Configure `compression` **only in `rfrpc.toml`** (under `[transport]` for the client default, or per `[[services]]` entry):

- `"auto"` (default): Adapts automatically and skips incompressible blocks to save CPU.
- `"on"` tries Zstandard on eligible blocks, useful for logs and repetitive text.
- `"off"`: Disables compression (recommended for already-encrypted/compressed streams or raw throughput benchmarks).

Both `auto` and `on` skip blocks smaller than 1 KiB. A compressed block must save at least 10% to be sent. If encoders are busy, the sender can transmit the original bytes. Use `off` for streams that mix secrets with untrusted input.

---

## Configuration fragments and environment variables

Set `includes` above the first table. Fragments may use TOML, YAML or JSON and must be in the main configuration directory or a subdirectory. The [split example](examples/split/) uses different files on each peer.

- **Client** — `includes = ["rules/site.toml"]` loads services or access entries. Replace `site.toml` with `bridge.toml` to try HTTP bridging without registering `site` twice.
- **Gateway** — `includes = ["rules/http.toml"]` loads gateway routes. Gateway fragments accept `[[routes]]`, `[[private_services]]`, `[[port_limits]]` and `[[grants]]`.
- **Environment variables**: Use `{ env = "RFRP_BACKEND" }` in supported fields (`listen`, `proxy_bind`, `server`, `client_id`, `port`, `host`, `target`); use `auth.token_env = "RFRP_KEY"` for connection secrets.

For a local check, run in `docs/examples/split`. For separate hosts, securely provision the same `RFRP_KEY` on both ends and set `RFRP_BACKEND` on the client.

```sh
RFRP_KEY=$(openssl rand -base64 32) || exit 1
export RFRP_KEY
export RFRP_BACKEND="127.0.0.1:8080"
rfrps verify -c gateway.toml
rfrpc verify -c client.toml
```

## Persistent mappings

1. Authorize the additional port first. The starter gateway only grants `6000`. To add `6001`, change the existing `[auth]` entry to `allow_ports = ["6000-6001"]`. If a named account has its own list, include both ports there too. Verify, then start the gateway or apply the [account changes](#tunnel-accounts).
2. In `rfrpc.toml`, set `local_reload = true`, `dynamic_services = true` and `store_file = "routes.store"` before the first table. Keep `local_status` enabled. The [starter client](examples/rfrpc.toml) already sets the first two options. Uncomment only `store_file`. Give the client write access to its directory and restart it when enabling Store or changing the path.
3. From a second terminal in the client directory, manage a new mapping. Use a name and port that are free.

```sh
rfrpc store add demo 6001:8080
rfrpc store ls
rfrpc store set demo 6001:8081
rfrpc store rm demo
```

Pass `-f item.toml` to `rfrpc store add` for richer HTTP or PTCP `access` definitions.

Store entries are managed separately from file mappings. `set` replaces a complete entry. For concurrent edits, inspect the revision with `rfrpc store ls -j` and pass `--if-revision N` when writing.

## Reload

All reload commands support `--dry-run -j` first to preview changes and return a `preview_id` / `previewId`, followed by `--if-preview <ID>` to apply atomically:

| What changed | Command | Notes |
|---|---|---|
| Client targets, services, or private access | `rfrpc reload -c rfrpc.toml` | Requires `local_reload = true` (plus `dynamic_services = true` to add/remove entries). |
| Gateway accounts & `allow_ports` | `rfrps reload users` | Reloads `[auth]` and `[auth.users.*]`. |
| Gateway shared HTTP/HTTPS/TCP routes | `rfrps reload routes` | Updates `[[routes]]` on existing shared listeners. |
| Gateway private-service allowlists | `rfrps reload private` | Updates `[[private_services]]`. |
| Gateway mTLS / SCRAM device grants | `rfrps reload grants` | Updates `[[grants]]`. |
| Gateway site TLS or tunnel TLS certs | `rfrps reload vhost` / `reload tls` | Run after replacing PEM files at their configured paths. |
| Gateway prewarmed pool limit | `rfrps reload pool` | Active clients need `dynamic_pool_limit = true`. |

> Startup-only settings (`listen`, `proxy_bind`, `server`, `transport.protocol`, `[web]`, `[metrics]`, `[ssh]`, `[log]`) require restarting the process.

## Dashboard and credentials

First-run auto-bootstrap enables the dashboard automatically; handwritten `rfrps.toml` files omit it unless you add `[web]` and open [http://127.0.0.1:7500/](http://127.0.0.1:7500/):

```toml
[web]
enabled = true
listen = "127.0.0.1:7500"   # Non-loopback binds also require TLS and sign-in credentials
user = "admin"
password = "REPLACE_WITH_A_UNIQUE_DASHBOARD_PASSWORD"
session_minutes = 720
# Optional read-only viewer: add [web.viewer] with a separate user and password
```

For a generated TOML with `web.password_hash`, run `rfrps admin reset -c rfrps.toml` in the gateway directory. Non-interactive resets write `.rfrps-admin-reset`. Collect the password securely and remove that temporary file. For `web.password`, edit the protected configuration directly. Restart `rfrps` in either case.

## Prometheus metrics

Expose a read-only Prometheus endpoint on loopback without enabling the dashboard:

```toml
[metrics]
enabled = true
listen = "127.0.0.1:9091"
```

Scrape `http://127.0.0.1:9091/metrics` for `rfrp_native_sessions`, `rfrp_native_mappings`, `rfrp_native_connections`, and `rfrp_native_payload_bytes_total` (includes open connections), or probe `/healthz`.

## Logs

Omit `[log]` for standard console output, or enable structured JSON/text logs with daily rotation:

```toml
[log]
to = "logs/gateway.jsonl"   # Keep "console" in containers
level = "info"              # trace | debug | info | warn | error
format = "json"             # "json" or "text"
max_days = 7
```

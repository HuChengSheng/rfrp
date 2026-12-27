# frp compatibility mode

[Overview](../README.md) · [简体中文](frp_zh.md) · [Proxy examples](frp-examples.md) · [Settings & operations](frp-settings.md) · [58-feature matrix](#frp-feature-compatibility) · [Native configuration](configuration.md)

With `--mode frp`, **rfrp v0.3.1** loads your existing `frps.toml` / `frpc.toml` (plus YAML, JSON, and legacy INI) and interoperates directly with **official frp v0.72.0** on one or both ends (default control port `7000`, versus `7443` in native mode).

| Deployment plan | Server command | Client command |
|---|---|---|
| Replace client only | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| Replace server only | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| Replace both ends, keep frp configs | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

## Try it on one machine

Create a private scratch directory (templates also live in [`docs/examples/frp/`](examples/frp/)) and generate a test token plus a short-lived TLS certificate:

```sh
umask 077
mkdir -m 700 frp-test && cd frp-test || exit 1
openssl rand -hex 32 > frp.token
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 \
  -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost" \
  -addext "basicConstraints=CA:FALSE" -keyout gateway.key -out gateway.crt
```

### Gateway file frps.toml

```toml
bindAddr = "127.0.0.1"
bindPort = 7000
proxyBindAddr = "127.0.0.1"
allowPorts = [{ single = 6000 }]
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
transport.tls.force = true
transport.tls.certFile = "gateway.crt"
transport.tls.keyFile = "gateway.key"
```

### Client file frpc.toml

```toml
serverAddr = "127.0.0.1"
serverPort = 7000
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
transport.tls.enable = true
transport.tls.trustedCaFile = "gateway.crt"
transport.tls.serverName = "localhost"
transport.wireProtocol = "v2"   # Use "v1" if connecting to a v1-only peer

[[proxies]]
name = "web"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = 6000
```

Validate and run (with a local test app listening on `127.0.0.1:8080`):

```sh
rfrps --mode frp verify -c frps.toml
rfrpc --mode frp verify -c frpc.toml
```

```sh
# Terminal 1
rfrps --mode frp -c frps.toml
```

```sh
# Terminal 2
rfrpc --mode frp -c frpc.toml
```

```sh
# Terminal 3, check forwarding and client status
curl -fsS http://127.0.0.1:6000/
rfrpc --mode frp -c frpc.toml st -n web
```

> For two hosts, bind `bindAddr` and `proxyBindAddr` to local IPs on the gateway. Set `serverAddr` to its reachable address. Use a gateway certificate covering its DNS name, set `transport.tls.serverName` to that name and point `trustedCaFile` to the matching trust certificate. Share `frp.token` securely and keep `gateway.key` only on the gateway.

## Before you switch

Review these 6 security-by-default differences before swapping an endpoint in an existing frp deployment:

| Check | Official frp v0.72.0 | rfrp `--mode frp` behavior |
|---|---|---|
| [Tunnel TLS](frp-settings.md#tls) | `frps` accepts plaintext unless TLS is forced | `rfrps` enforces TLS by default (check that legacy `frpc` does not set `transport.tls.enable = false`); configure a CA on `rfrpc` to verify the server |
| [OIDC](frp-settings.md#oidc) | Offers `insecureSkipVerify` | `rfrpc` rejects `insecureSkipVerify = true`; configure `auth.oidc.trustedCaFile` for private CAs |
| [Management](frp-settings.md#management) | Plaintext HTTP dashboard can bind `0.0.0.0`; `frpc status` needs Web API | Non-loopback web listeners require TLS and credentials; `rfrpc st` works via local IPC without opening a web port |
| [HTTP routing](frp-examples.md#http-routing) | Appends `X-Forwarded-For`; HTTP groups inherit first member's policy | `rfrps` sets `X-Forwarded-For` from the direct peer IP and rejects group members with conflicting auth/header rules |
| [XTCP](frp-examples.md#xtcp) | Direct NAT traversal with optional STCP fallback | `rfrpc` uses IPv4 candidates for direct XTCP; configure `fallbackTo` STCP when direct UDP is uncertain |
| [Plugins](frp-examples.md#plugins) | SOCKS5 supports TCP `CONNECT` only. Server plugins can rewrite registration data. | The same SOCKS5 limit applies. `rfrps` rejects plugin changes to the authenticated identity, proxy name or type. |

## Using existing files

If you prefer not to add `--mode frp` to your service command line, point `rfrpc -c launch.toml` (or `rfrps`) at a tiny wrapper file:

```toml
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### Dynamic mappings in frp mode

Set `store.path = "frpc.store"` at the top of `frpc.toml` in a writable directory. For HTTP management, also enable the client’s `webServer` and configure credentials. See [Store endpoints](frp-settings.md#store). Use a separate file for native `store_file`.

### Check before rolling back

If you used rfrp-specific extension fields (such as `rfrpLocalStatus`, `rfrpBackendCAFile`, or `rfrpVhostTLS`), run `--upstream` before switching back to official `frpc` / `frps` to list fields that upstream rejects:

```sh
rfrpc --mode frp verify --upstream -c frpc.toml
rfrps --mode frp verify --upstream -c frps.toml
```

## frp feature compatibility

[Proxies & visitors](#proxies-and-visitors) · [Client plugins](#client-plugins) · [Auth & transport](#authentication-and-transport) · [Traffic & config](#traffic-and-configuration) · [Management & SDK](#management-and-extensions) · [Unsupported](#unsupported-features) · [IPv6 & UDP](#ipv6-and-udp)

Of the **58 features** compared with frp v0.72.0, **51 are supported and 7 are partially supported** in `--mode frp`. All eight proxy types were tested in both directions (`rfrpc → frps` and `frpc → rfrps`). See each row for scope and limits.

### Proxies and visitors

| ID | Feature | Status | Tested scope | Notes |
|---|---|---|---|---|
| A01 | [TCP](frp-examples.md#ssh-over-tcp) | Supported | Bidirectional | Fixed/auto ports, concurrent streams, reconnects, and port release. |
| A02 | [UDP](frp-examples.md#udp-and-dns) | Supported | Bidirectional | Multi-source associations and empty datagrams; see [IPv6 and UDP](#ipv6-and-udp) for packet limits. |
| A03 | [HTTP](frp-examples.md#http-routing) | Supported | Bidirectional | Host/subdomain/path routing, Basic auth, header rewrites, and WebSocket upgrades. |
| A04 | [HTTPS](frp-examples.md#https) | Supported | Bidirectional | SNI passthrough and single-level wildcard domains. |
| A05 | [TCPMUX](frp-examples.md#tcpmux) | Supported | Bidirectional | Shared port over HTTP `CONNECT` with optional Basic auth. |
| A06 | [STCP](frp-examples.md#stcp-and-sudp) | Supported | 3-peer | Private TCP relay, cross-user `allowUsers`, and secret validation. |
| A07 | [SUDP](frp-examples.md#stcp-and-sudp) | Supported | 3-peer | Private UDP relay with per-source isolation. |
| A08 | [XTCP](frp-examples.md#xtcp) | Supported | 3-peer | Direct QUIC/KCP over IPv4 with `fallbackTo` STCP fallback. |
| A09 | [NAT hole punching](frp-examples.md#xtcp) | Partial | 3-peer | STUN discovery and IPv4 candidates (no IPv6 hole punching). |
| A10 | [VirtualNet](frp-examples.md#virtualnet) | Partial | Linux TUN | Verified on Linux TUN (macOS untested; Windows TUN unsupported). |
| A11 | [SSH tunnel gateway](frp-examples.md#ssh-gateway) | Partial | OpenSSH | `rfrps` supports TCP/HTTP/HTTPS/TCPMUX/STCP; requires unencrypted host key and option-free `authorized_keys` lines. |

### Client plugins

| ID | Feature | Status | Tested scope | Notes |
|---|---|---|---|---|
| A12 | [`http2http`](frp-examples.md#client-plugins) | Supported | Bidirectional | Host rewrite, HTTP/1.1, and optional h2c. |
| A13 | [`http2https`](frp-examples.md#https) | Supported | Bidirectional | Supports optional `rfrpBackendCAFile` origin verification. |
| A14 | [`https2http`](frp-examples.md#https) | Supported | Bidirectional | Client TLS termination (including HTTP/2) to HTTP/h2c origin. |
| A15 | [`https2https`](frp-examples.md#https) | Supported | Bidirectional | Client TLS termination with re-encrypted HTTPS origin connections. |
| A16 | [`http_proxy`](frp-examples.md#client-plugins) | Supported | Bidirectional | HTTP requests, HTTPS `CONNECT`, and Basic auth. |
| A17 | [`socks5`](frp-examples.md#client-plugins) | Supported | Bidirectional | TCP `CONNECT` with optional auth (`BIND` and `UDP ASSOCIATE` unsupported). |
| A18 | [`static_file`](frp-examples.md#static-files) | Supported | Bidirectional | Static directories, Range requests, `stripPrefix`, and Basic auth. |
| A19 | [`unix_domain_socket`](frp-examples.md#unix-sockets) | Supported | Linux | Unix stream sockets and Linux abstract sockets. |
| A20 | [`tls2raw`](frp-examples.md#client-plugins) | Supported | Bidirectional | Client TLS termination forwarding raw bytes, plus PROXY v1/v2. |
| A21 | [`virtual_net`](frp-examples.md#virtualnet) | Supported | Linux | Routes virtual subnet packets over STCP or XTCP. |

### Authentication and transport

| ID | Feature | Status | Tested scope | Notes |
|---|---|---|---|---|
| B01 | [Login & reconnection](frp-settings.md#reconnection-and-logs) | Supported | Bidirectional | Automatic reconnect and same-run session handoff. |
| B02 | [Proxy lifecycle](frp-settings.md#reload) | Supported | Bidirectional | Registration, withdrawal, and same-name replacement. |
| B03 | [Work-connection pool](frp-settings.md#connection-pooling) | Supported | Bidirectional | Prewarming (`poolCount` up to `373` on `rfrpc`), replenishment, and idle reaping. |
| B04 | [Heartbeats & timeouts](frp-settings.md#reconnection-and-logs) | Supported | Bidirectional | Ping/Pong, authenticated heartbeats, and timeout recovery. |
| B05 | [TCP & yamux multiplexing](frp-settings.md#transports) | Supported | Bidirectional | `transport.tcpMux` on or off. |
| B06 | [KCP](frp-settings.md#transports) | Supported | Bidirectional | KCP over UDP with or without multiplexing. |
| B07 | [QUIC](frp-settings.md#transports) | Supported | Bidirectional | QUIC TLS and bidirectional streams (bypasses `proxyURL`). |
| B08 | [WebSocket & WSS](frp-settings.md#transports) | Supported | Bidirectional | Native WS and WSS listeners on `rfrps`. |
| B09 | [Outbound proxies & DNS](frp-settings.md#outbound-proxy) | Supported | Bidirectional | HTTP(S), SOCKS5, NTLMv2, `http_proxy`, custom DNS, and local source IP. |
| B10 | [Wire protocol v1](frp-settings.md#transports) | Supported | Bidirectional | Full control and data compatibility with upstream default v1. |
| B11 | [Wire protocol v2](frp-settings.md#transports) | Supported | Bidirectional | `transport.wireProtocol = "v2"` across TCP, KCP, QUIC, WS, and WSS. |
| B12 | [UDP framing](#ipv6-and-udp) | Supported | Bidirectional | Up to `7,400` bytes on v1; up to `65,507` bytes with v2 `binary-v1`. |
| B13 | [TLS & mTLS](frp-settings.md#tls) | Supported | Bidirectional | TLS required by default on `rfrps`; optional client certificate verification. |
| B14 | [Per-proxy encryption & Snappy](frp-settings.md#encryption-and-compression) | Supported | Bidirectional | `useEncryption` and `useCompression` per proxy. |
| B15 | [Token auth](frp-settings.md#token) | Supported | Bidirectional | Login plus `HeartBeats` and `NewWorkConns` scopes. |
| B16 | [OIDC auth](frp-settings.md#oidc) | Supported | Bidirectional | Token fetch and JWT verification (rejects `insecureSkipVerify = true`). |
| B17 | [File & exec token sources](frp-settings.md#token) | Supported | Bidirectional | `file` and `exec` (`exec` requires `--allow-unsafe=TokenSourceExec`). |

### Traffic and configuration

| ID | Feature | Status | Tested scope | Notes |
|---|---|---|---|---|
| C01 | [Port allocation & `allowPorts`](frp-settings.md#ports) | Supported | Bidirectional | Fixed ports, `remotePort = 0`, and `maxPortsPerClient`. |
| C02 | [Load-balancer groups](frp-settings.md#load-balancing) | Supported | Bidirectional | TCP/HTTP/HTTPS/TCPMUX groups (`rfrps` enforces matching HTTP group policies). |
| C03 | [Health checks](frp-settings.md#health-checks) | Supported | Bidirectional | TCP and HTTP probes with automatic ejection and recovery. |
| C04 | [Bandwidth limits](frp-settings.md#bandwidth) | Supported | Bidirectional | Client- or server-enforced caps (`KB`/`MB`). |
| C05 | [PROXY protocol](frp-settings.md#source-addresses) | Supported | Bidirectional | `v1` and `v2` source-address headers. |
| C06 | [Names, metadata & annotations](frp-settings.md#names-and-metadata) | Supported | Bidirectional | `user` prefixing, `metadatas`, and `annotations`. |
| C07 | [Config formats & INI migration](frp-settings.md#configuration-files) | Partial | Both ends | TOML, YAML, JSON, and legacy INI migration (unknown fields rejected). |
| C08 | [Templates & `includes`](frp-settings.md#environment-variables-and-includes) | Partial | Both ends | `.Envs`, `parseNumberRangePair`, and `includes` (subset of Go `printf` verbs). |
| C09 | [Config directories & CLI proxies](frp-settings.md#configuration-files) | Supported | Client | `--config-dir` multi-instance runs and single-proxy CLI subcommands. |
| C10 | [Client hot reload](frp-settings.md#reload) | Supported | Client | Reload proxies, visitors, STUN, and `--dns`. |
| C11 | [Dynamic Store](frp-settings.md#store) | Supported | Client | `store.path` persistence and HTTP Store CRUD. |
| C12 | [Log rotation & redaction](frp-settings.md#reconnection-and-logs) | Supported | Both ends | Daily log retention, field-level errors, and secret redaction. |

### Management and extensions

| ID | Feature | Status | Tested scope | Notes |
|---|---|---|---|---|
| D01 | [Client CLI](frp-settings.md#status) | Supported | Client | Status, reload, stop, and `nathole discover`. |
| D02 | [Gateway runtime queries](frp-settings.md#status) | Supported | Gateway | Compatible dashboard APIs plus `rfrps status/proxies/conn`. |
| D03 | [Client Web API](frp-settings.md#client-web-interface) | Supported | Client | Status view, config read/write, reload, and Store API. |
| D04 | [Gateway dashboard & API](frp-settings.md#gateway-dashboard) | Supported | Gateway | Built-in read-only console plus upstream dashboard API compatibility. |
| D05 | [Traffic accounting](frp-settings.md#monitoring) | Supported | Bidirectional | Per-proxy and per-port byte counters. |
| D06 | [Prometheus & diagnostics](frp-settings.md#monitoring) | Partial | Both ends | `/metrics`, `/healthz`, and Linux CPU profiling (no Go heap pprof). |
| D07 | [Server HTTP management plugins](frp-examples.md#gateway-plugins) | Supported | Gateway | All 6 callback hooks (rejects identity or proxy-type rewrites). |
| D08 | [Embedded Rust SDKs](frp-settings.md#embedded-sdks) | Partial | Rust host | `Client::start_frp` / `Gateway::load_frp` (requires TLS and auth). |

### Unsupported features

| Related ID | Unsupported sub-feature | Notes & alternatives |
|---|---|---|
| `A09` | XTCP hole punching over IPv6 | Direct candidates are IPv4-only; configure STCP fallback on IPv6 networks. |
| `A10` | VirtualNet on Windows | TUN virtual networking is available on Unix targets only. |
| `A11` | SSH `authorized_keys` option prefixes | Use dedicated option-free public key lines for `sshTunnelGateway`. |
| `A11` | SSH proxy commands with `-t` or `--token` (source builds after v0.3.1) | [Use a public key or enter the token at the SSH password prompt](frp-examples.md#ssh-gateway). Configuring authorized keys disables password login. |
| `A17` | SOCKS5 `BIND` and `UDP ASSOCIATE` | Both implementations offer TCP `CONNECT` only. Use `udp` or `sudp` for UDP. |
| `D06` | Go-specific `pprof` endpoints (`heap`, `goroutine`, `trace`) | Returns `404` / `501` in the Rust runtime. |
| `D08` | Web, monitoring, Store and SSH gateway in frp-mode SDKs | Use the standalone binaries for these features in frp mode. Native SDKs offer client Store operations and an optional SSH listener on the gateway. |

### IPv6 and UDP

- **Multi-IP gateways**: In `--mode frp`, bind `proxyBindAddr` to a specific IP if callers require UDP replies from that exact address (or use [native UDP forwarding](configuration.md#udp-forwarding), which preserves destination IPs automatically).
- **Large UDP datagrams** — `udpPacketSize` defaults to 1,500 bytes on each end. The v1 limit is 7,400 bytes. Larger payloads require v2 with `binary-v1` negotiated on both peers, up to 65,507 bytes. See the [UDP example](frp-examples.md#udp-and-dns).

## More examples

- **Proxy recipes**: [TCP/SSH](frp-examples.md#ssh-over-tcp) · [HTTP](frp-examples.md#http-routing) · [HTTPS](frp-examples.md#https) · [UDP/DNS](frp-examples.md#udp-and-dns) · [STCP/SUDP](frp-examples.md#stcp-and-sudp) · [XTCP](frp-examples.md#xtcp)
- **Operations & tuning**: [Config & templates](frp-settings.md#configuration-files) · [TLS & OIDC](frp-settings.md#authentication) · [Transports](frp-settings.md#transports) · [Load balancing](frp-settings.md#load-balancing) · [Web & CLI](frp-settings.md#management)

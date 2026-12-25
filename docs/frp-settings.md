# frp compatibility settings and operations

[简体中文](frp-settings_zh.md) · [frp overview](frp.md) · [Proxy examples](frp-examples.md) · [58-feature matrix](frp.md#frp-feature-compatibility)

This page covers configuration settings and day-to-day operations in `--mode frp` (field names follow **official frp v0.72.0**; place top-level TOML keys before any `[[proxies]]` or `[[visitors]]` tables).

| Area | Sections |
|---|---|
| Config files & templates | [Formats & INI migration](#configuration-files) · [Env vars & `includes`](#environment-variables-and-includes) · [Names & metadata](#names-and-metadata) · [Port ranges](#port-ranges) |
| Management, reload & metrics | [Gateway dashboard](#gateway-dashboard) · [Client Web API](#client-web-interface) · [Store](#store) · [CLI status](#status) · [Hot reload](#reload) · [Prometheus](#monitoring) |
| Auth & security | [Token](#token) · [OIDC](#oidc) · [TLS & mTLS](#tls) · [Per-proxy encryption & compression](#encryption-and-compression) |
| Transports & traffic | [Ports](#ports) · [TCP / KCP / QUIC / WS](#transports) · [Outbound proxy](#outbound-proxy) · [Connection pooling](#connection-pooling) · [Bandwidth](#bandwidth) · [Load balancing & health checks](#load-balancing) |

## Configuration files

Supports TOML (recommended), YAML, JSON, and legacy INI (`rfrpc help migrate` shows how to convert INI to TOML). Unknown fields are rejected by default; run `verify --upstream` before rolling back to official binaries (see [Check before rolling back](frp.md#check-before-rolling-back)).

### Environment variables and includes

Use top-level `includes = ["routes/*.toml"]` in `frpc.toml` to load proxy fragments. Templates use `{{ .Envs.VAR_NAME }}`. Leave numeric values unquoted. Set the variables in the environment that starts the process.

```sh
export GUIDE_PORT=6000
```

Set only the variables used by the selected examples. For a local trial, generate separate temporary passwords in the shell that starts the processes.

```sh
GUIDE_WEB_PASS=$(openssl rand -hex 32) || exit 1
GUIDE_CLIENT_PASS=$(openssl rand -hex 32) || exit 1
GUIDE_METRICS_PASS=$(openssl rand -hex 32) || exit 1
GUIDE_GROUP=$(openssl rand -hex 32) || exit 1
export GUIDE_WEB_PASS GUIDE_CLIENT_PASS GUIDE_METRICS_PASS GUIDE_GROUP
```

For persistent deployments, provide stable values through your service manager. All members of a group need the same `GUIDE_GROUP`. Obtain `GUIDE_OIDC_SECRET` from your identity provider. Run the checks below before validation and startup. `verify` can miss empty variables.

```toml
[[proxies]]
name = "guide"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = {{ .Envs.GUIDE_PORT }}
```

Run multiple independent clients with `rfrpc --mode frp --config-dir ./clients`.

### Names and metadata

Setting top-level `user = "lab"` registers proxy `web` as `lab.web` on the gateway (cross-user STCP/XTCP visitors set `serverUser = "lab"`). Attach non-secret labels with `metadatas.site = "east"` or per-proxy `annotations.owner = "ops"`.

### Port ranges

Expand contiguous port pairs with Go templates (authorize `[{ start = 6000, end = 6002 }]` in `allowPorts` on the gateway):

```gotemplate
{{ range $_, $pair := parseNumberRangePair "8080-8082" "6000-6002" }}
[[proxies]]
name = "app-{{ $pair.Second }}"
type = "tcp"
localIP = "127.0.0.1"
localPort = {{ $pair.First }}
remotePort = {{ $pair.Second }}
{{ end }}
```

## Management

### Gateway dashboard

Enable the dashboard in `frps.toml`. A non-loopback bind on `rfrps` requires `webServer.tls.certFile`, `webServer.tls.keyFile` and sign-in credentials.

```sh
: "${GUIDE_WEB_PASS:?Set GUIDE_WEB_PASS before starting the process}"
```

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7500
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_WEB_PASS }}"
```

### Client web interface

Enable `webServer` at the top of `frpc.toml` when you want HTTP config reload or Store APIs.

```sh
: "${GUIDE_CLIENT_PASS:?Set GUIDE_CLIENT_PASS before starting the process}"
```

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7400
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_CLIENT_PASS }}"
```

### Store

Set `store.path = "frpc.store"` at the top of `frpc.toml` and give the client write access to the directory. HTTP management also requires the client `webServer` above and HTTP Basic credentials.

| Operation | Proxies | Visitors |
|---|---|---|
| GET / POST | `/api/store/proxies` | `/api/store/visitors` |
| GET / PUT / DELETE | `/api/store/proxies/{name}` | `/api/store/visitors/{name}` |

List stored proxies with `curl -fsS -u ops http://127.0.0.1:7400/api/store/proxies`. Entries defined only in `frpc.toml` do not appear here. Read an existing entry by name, for example `/api/store/proxies/web`.

Send JSON with `name`, `type` and the matching type object for `POST` and `PUT`. For `PUT`, the name must match the path. For a `400` response check the body first. For `405` check whether the `PUT` or `DELETE` path is missing the entry name.

### Status

Unlike official `frpc status` (which requires `webServer`), single-file `rfrpc` provides same-user local IPC queries out of the box:

```sh
rfrpc st --mode frp -c frpc.toml
rfrps status
rfrps proxy 6000
```

### Reload

With `webServer` enabled on the client, edit `frpc.toml` (proxies, visitors, or STUN; add `--dns` to refresh `dnsServer`) and hot-reload:

```sh
rfrpc --mode frp verify -c frpc.toml
rfrpc reload --mode frp -c frpc.toml
```

(Changes to login credentials, tunnel transport, or `webServer` bind addresses require a restart.)

### Reconnection and logs

- **Retry initial login failures**: Set `loginFailExit = false` at the top of `frpc.toml` (established sessions reconnect automatically by default).
- **Logging**: Configure `log.to = "console"` (or a file path), `log.level = "info"`, and `log.maxDays = 7`.

## Monitoring

Expose a dedicated Prometheus endpoint in `frps.toml` or `frpc.toml`.

```sh
: "${GUIDE_METRICS_PASS:?Set GUIDE_METRICS_PASS before starting the process}"
```

```toml
metricsServer.addr = "127.0.0.1"
metricsServer.port = 7501
metricsServer.user = "monitor"
metricsServer.password = "{{ .Envs.GUIDE_METRICS_PASS }}"
```

- `GET /healthz` returns `200` anonymously; `GET /metrics` uses HTTP Basic auth (`rfrpc` exports Rust process metrics rather than `go_*` runtime metrics).

## Authentication

### Token

Token auth is the default—use `file` (recommended), inline `auth.token`, or `exec` (`exec` requires `--allow-unsafe=TokenSourceExec`):

```toml
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
auth.additionalScopes = ["HeartBeats", "NewWorkConns"]   # Optional; match on both ends
```

### OIDC

Authenticate against an HTTPS identity provider (`rfrpc` rejects `insecureSkipVerify = true`; use `auth.oidc.trustedCaFile` for private CAs).

```sh
: "${GUIDE_OIDC_SECRET:?Set GUIDE_OIDC_SECRET before starting the process}"
```

```toml
# frps.toml
auth.method = "oidc"
auth.oidc.issuer = "https://id.example.org"
auth.oidc.audience = "guide-tunnel"

# frpc.toml
auth.method = "oidc"
auth.oidc.clientID = "guide-agent"
auth.oidc.clientSecret = "{{ .Envs.GUIDE_OIDC_SECRET }}"
auth.oidc.audience = "guide-tunnel"
auth.oidc.tokenEndpointURL = "https://id.example.org/oauth2/token"
```

### TLS

- **Server verification (recommended)**: Set `transport.tls.force = true`, `certFile`, and `keyFile` in `frps.toml`; set `transport.tls.enable = true`, `serverName`, and `trustedCaFile` (or `useSystemCa = true`) in `frpc.toml`.
- **Mutual TLS (mTLS)**: Add `transport.tls.trustedCaFile` on `frps` to verify client certificates, and add client `certFile` + `keyFile` on `frpc` (keep Token or OIDC login enabled alongside mTLS).

### Encryption and compression

Set per-proxy inside `[[proxies]]` (`useEncryption` is usually unnecessary when tunnel TLS is enabled):

```toml
transport.useEncryption = false
transport.useCompression = true     # Snappy compression
```

## Ports

- `bindAddr` / `bindPort` set the control listener; `proxyBindAddr` sets the bind IP for mapped ports.
- `allowPorts = [{ single = 6000 }, { start = 6100, end = 6199 }]` restricts public ports; clients can request an automatic port with `remotePort = 0`, capped by `maxPortsPerClient`.

## Transports

`transport.tcpMux` defaults to `true` (yamux multiplexing); `transport.wireProtocol` accepts `"v1"` (default) or `"v2"`.

| Protocol | Gateway `frps.toml` | Client `frpc.toml` |
|---|---|---|
| TCP (default) | `bindPort = 7000` | `serverPort = 7000`, `transport.protocol = "tcp"` |
| KCP (UDP) | `kcpBindPort = 7001` | `serverPort = 7001`, `transport.protocol = "kcp"` |
| QUIC (UDP) | `quicBindPort = 7002` | `serverPort = 7002`, `transport.protocol = "quic"` |
| WebSocket / WSS | Uses TCP `bindPort` | `transport.protocol = "websocket"` or `"wss"` |

### Outbound proxy

Set top-level `transport.proxyURL = "http://127.0.0.1:3128"` in `frpc.toml` (`http`, `https`, `socks5`, `ntlm`; falls back to lowercase `http_proxy` env var; bypassed by QUIC).

### Connection pooling

Set top-level `transport.maxPoolCount = 5` in `frps.toml` and `transport.poolCount = 2` in `frpc.toml` to keep prewarmed work connections ready.

## Bandwidth

Cap per-proxy throughput inside `[[proxies]]` (`KB` or `MB`):

```toml
transport.bandwidthLimit = "2MB"
transport.bandwidthLimitMode = "client"   # "client" (default) or "server"
```

## Load balancing

Share the same `remotePort`, `loadBalancer.group`, and `loadBalancer.groupKey` across multiple clients (`rfrps` requires matching domain, auth, and header policies within an HTTP group).

```sh
: "${GUIDE_GROUP:?Set GUIDE_GROUP before starting the process}"
```

```toml
[[proxies]]
name = "guide-a"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = 6000
loadBalancer.group = "docs"
loadBalancer.groupKey = "{{ .Envs.GUIDE_GROUP }}"
healthCheck.type = "tcp"
healthCheck.intervalSeconds = 5
healthCheck.timeoutSeconds = 2
healthCheck.maxFailed = 2
```

### Health checks

Use `healthCheck.type = "tcp"`, or switch to `"http"` with `healthCheck.path = "/ready"` (expects `2xx`). Inspect probe status from the client via `rfrpc st guide-a -H --mode frp -c frpc.toml`.

### Source addresses

When your backend expects PROXY Protocol headers, set `transport.proxyProtocolVersion = "v2"` (or `"v1"`) inside `[[proxies]]`.

## Embedded SDKs

Embed compatibility mode in Rust with `Client::start_frp` (`rfrp-client`) and `Gateway::load_frp` (`rfrp-server`), both requiring TLS and Token/OIDC authentication—see the [client SDK guide](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README.md#run-the-frp-demo) and [server SDK guide](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README.md#run-the-frp-demo).

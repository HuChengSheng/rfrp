# Configuring and operating rfrp in frp mode

[简体中文](frp-settings_zh.md) · [Start here](frp.md) · [Mapping examples](frp-examples.md) · [Feature table](frp.md#frp-feature-compatibility)

Use [frps.toml](examples/frp/frps.toml) for frps or `rfrps --mode frp` and [frpc.toml](examples/frp/frpc.toml) for frpc or `rfrpc --mode frp`. These are edits to the [working example](frp.md#try-it-on-one-machine). Replace existing keys when a value changes. In TOML, put top-level keys before any table headers. Examples use frp v0.72.0 field names.

| Task | Sections |
|---|---|
| Maintain client files | [Formats and includes](#configuration-files) · [Port ranges](#port-ranges) · [Reload](#reload) · [Rollback](frp.md#check-before-rolling-back) |
| Check a running service | [Dashboard and client UI](#management) · [Store](#store) · [Status](#status) · [Prometheus](#monitoring) |
| Protect the tunnel | [Token](#authentication) · [OIDC](#oidc) · [TLS](#tls) · [Encryption and compression](#encryption-and-compression) |
| Select a path | [Ports](#ports) · [TCP, KCP and QUIC](#transports) · [Outbound proxy](#outbound-proxy) · [Prewarming](#connection-pooling) |
| Manage backends | [Bandwidth](#bandwidth) · [Groups](#load-balancing) · [Health checks](#health-checks) · [Client IP](#source-addresses) |

## Configuration files

frp mode accepts TOML, YAML, JSON and legacy INI. Use TOML for new files. Run `rfrpc help migrate` or `rfrps help migrate` for INI conversion. Keep `http2http` and `tls2raw` in a modern format before switching back to frpc v0.72.0. Verify the converted file and check the expanded proxy names.

**Parser differences.** rfrp rejects unknown fields by default. Complex YAML keys, custom tags, large numbers and some Go template formatting operations can differ. Prefer simple string keys and decimal port numbers. Use `verify --upstream` to check the [official field set](frp.md#check-before-rolling-back).

### Environment variables and includes

Remove the sample mapping from frpc.toml. Add `includes = ["routes/*.toml"]` at the top level. Create `routes/web.toml` next to the main file and use the block below. Set `GUIDE_PORT=6000` in the environments used for verification, startup and reload.

```toml
[[proxies]]
name = "guide"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = {{ .Envs.GUIDE_PORT }}
```

Set `GUIDE_PORT` to a decimal port number and leave the template expression unquoted. Use unique mapping names across the main file and includes. Keep login, transport and Web settings in the main file. To run several independent clients, put their complete files in a separate directory and check them with `rfrpc verify --mode frp --config-dir clients`.

### Names and metadata

Set `user = "lab"` at the top level to give a proxy named `web` the gateway name `lab.web`. For a visitor in a different namespace, set `serverUser = "lab"`, `serverName = "web"` and check the provider's `allowUsers`. A `clientID` identifies a client instance. The credential comes from `auth`.

To label the client, set `metadatas.site = "east"` at the top of `frpc.toml`. To label one mapping, set it under that `[[proxies]]` entry or add `annotations.owner = "ops"`. Keep credentials out of both fields.

### Port ranges

To publish three successive backends, replace `allowPorts` on the gateway with `[{ start = 6000, end = 6002 }]`. Replace the sample mapping with this template. Each generated port is checked separately.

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

The first pair sends gateway port 6000 to local port 8080. Verify all three names before opening the port range in a firewall.

## Management

### Gateway dashboard

Set a random `GUIDE_WEB_PASS` in the gateway process environment. Add the following to frps.toml and restart the gateway. Open `http://127.0.0.1:7500/` on that host.

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7500
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_WEB_PASS }}"
```

**Gateway difference.** frps permits an HTTP dashboard on a non-loopback address. With rfrps, set `webServer.tls.certFile`, `webServer.tls.keyFile` and nonempty credentials before changing the address. The management certificate is independent of the tunnel certificate. rfrps supplies its own read-only console along with compatible frp API routes. Check [management coverage](frp.md#management-and-extensions) before migrating automation.

### Client web interface

To edit and reload the configuration through the local API, set a separate `GUIDE_CLIENT_PASS` and add the following to frpc.toml. Start the client and open `http://127.0.0.1:7400/`. Send management requests only from trusted hosts.

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7400
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_CLIENT_PASS }}"
```

**Client difference.** Official frpc exposes an administration UI. The built-in rfrpc pages show proxy status, XTCP paths and datagram counters. Use the API for configuration and Store writes. Plain HTTP is restricted to loopback on rfrpc. When binding remotely, use TLS and credentials. A custom `webServer.assetsDir` must work with same-origin script restrictions.

### Store

Set `store.path = "frpc.store"` at the top of `frpc.toml`. Relative paths start at the main configuration directory. Give the service user read and write access to the directory. After enabling the client Web interface, run the commands below and enter the password when prompted. Protect the output as sensitive configuration.

```sh
curl -fsS -u ops http://127.0.0.1:7400/api/store/proxies
curl -fsS -u ops http://127.0.0.1:7400/api/store/visitors
```

Use POST on a collection to create an entry and PUT or DELETE on a named entry to change or remove it. An enabled Store entry overrides a file entry of the same kind and name. Removing it can reactivate the file entry. rfrpc rejects duplicates within a collection. Check the effective target after removal. See [storage and permissions](frp.md#dynamic-mappings-in-frp-mode).

A nonempty top-level `start` list selects names across the main file, includes and Store. A new mapping can be saved but remain inactive if its name is absent. For individual switches, leave `start` empty and set `enabled = false` on the proxy or visitor to disable it.

### Status

Official `frpc status -c frpc.toml` needs its Web API. With a single file and no `webServer.port`, rfrpc defaults to same-user IPC for local status. Run the commands on the machine hosting each Rust process.

```sh
rfrpc st --mode frp -c frpc.toml -n web -j
rfrps status
rfrps proxy 6000
rfrps conn -p 6000
```

**rfrpc only.** `rfrpLocalStatus = false` disables local IPC. Setting it to `true` requires IPC and conflicts with an enabled Web listener. To inspect a running IPC client after a bad file edit, use `rfrpc st --local --mode frp -c frpc.toml`.

### Reload

Enable the client Web listener first. Verify the edited file, reload it, then query the specific mapping and send a real request.

```sh
rfrpc --mode frp verify -c frpc.toml
rfrpc reload --mode frp -c frpc.toml
rfrpc st --mode frp -c frpc.toml -n web
```

| Change | Action on rfrpc |
|---|---|
| Proxies, visitors, STUN settings | Reload the client. |
| `dnsServer` | Add `--dns` to reload. It applies to future lookups and restarts named UDP/SUDP backends. |
| Login, tunnel transport or management listener | Restart the client. A successful mapping reload does not apply these settings. |

**Renewed site certificates.** Like frpc, rfrpc can reread `crtPath` and `keyPath` on a file reload for an unchanged `https2http` or `https2https` mapping. If the new files at the same paths form an invalid pair, it can keep the previous certificate and log a warning. Check a fresh TLS handshake after renewal. A successful reload alone does not prove the certificate changed.

### Reconnection and logs

| Symptom | Setting or check |
|---|---|
| Client starts before the gateway | `loginFailExit` defaults to `true`. Set `loginFailExit = false` if the first failed login should retry. After a session has been established, rfrpc reconnects on loss. |
| Missing heartbeat | `rfrpc hb --mode frp -c frpc.toml` shows application pings. `rfrpc ka --mode frp -c frpc.toml` checks yamux keepalive separately. With TCP multiplexing disabled, rfrpc defaults to a 30-second heartbeat interval and 90-second timeout. |
| A mapping disappears | Run `rfrpc info --mode frp -c frpc.toml` and check proxy and health status. Re-registering a name can create a new mapping. Read the current owner from the gateway. |
| Collect logs | Set `log.to = "console"` and `log.level = "info"` on each process. For file output, choose a writable path per process and set `log.maxDays`. Rust log wording and exit codes can differ from frp. Prefer structured status queries for scripts. |

## Monitoring

For Prometheus, add a dedicated listener to frps.toml. Use a separate random password in `GUIDE_METRICS_PASS`. frpc.toml can also use `metricsServer`, with a different port if both processes share a host.

```toml
metricsServer.addr = "127.0.0.1"
metricsServer.port = 7501
metricsServer.user = "monitor"
metricsServer.password = "{{ .Envs.GUIDE_METRICS_PASS }}"
```

```sh
curl -fsS -o /dev/null -w '%{http_code}\n' http://127.0.0.1:7501/healthz
curl -fsS -u monitor http://127.0.0.1:7501/metrics
```

- `/healthz` returns 200 without authentication when the listener responds. To check that a mapping works, probe its public endpoint.
- Set separate credentials and TLS in `metricsServer`. The legacy `enablePrometheus` option exposes metrics through `webServer`. Dashboard traffic history covers up to seven days and resets on restart. Scrape periodically for longer retention.
- **Client metrics.** Official frpc exports Go runtime metrics. rfrpc exports Rust process metrics and SUDP source counters such as `rfrp_sudp_active_sources`. Review dashboards that select `go_*` series before switching.
- **Runtime difference.** For diagnostics use `metricsServer.pprofEnable`, disabled by default. frp v0.72.0 still permits the older profiling option. rfrp rejects `webServer.pprofEnable = true`. It supports selected CPU and symbol endpoints. Go heap and allocation profiles return 404. With profiling enabled, goroutine and trace requests return 501. See [platform coverage](frp.md#unsupported-features).
## Authentication

### Token

Token is the default authentication method. The local example uses a shared secret. For a new deployment, create `frp.token` once in a private directory as shown in the [local test](frp.md#try-it-on-one-machine). Transfer the same value securely to the other host. The example below adds two optional scopes to **both** files.

```toml
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
auth.additionalScopes = ["HeartBeats", "NewWorkConns"]
```

| Source | Usage and limits |
|---|---|
| Inline | Use `auth.token` instead of both `auth.tokenSource` lines. Keep shared secrets out of version control. |
| File | rfrp reads the shared token at startup from a regular file up to 64 KiB. Plan a coordinated restart for rotation. |
| Command | `auth.tokenSource.type = "exec"` requires an explicit `--allow-unsafe=TokenSourceExec` on each Rust process that executes a helper. Include the flag for `verify` too. Verification checks the configuration without running the command. Windows requires an `.exe`. |

The optional `additionalScopes` list authenticates heartbeats and new work connections in addition to login. Configure matching scopes on both ends. If rfrpc is waiting for a startup helper, Ctrl+C or SIGTERM cancels it.

### OIDC

Replace the token settings on both ends. The following is a template for an existing identity provider. Substitute the issuer, audience, token URL and client credentials assigned by that provider. Set `GUIDE_OIDC_SECRET` before launching the client.

```toml
# frps.toml
auth.method = "oidc"
auth.oidc.issuer = "https://id.example.org"
auth.oidc.audience = "guide-tunnel"
```

```toml
# frpc.toml
auth.method = "oidc"
auth.oidc.clientID = "guide-agent"
auth.oidc.clientSecret = "{{ .Envs.GUIDE_OIDC_SECRET }}"
auth.oidc.audience = "guide-tunnel"
auth.oidc.tokenEndpointURL = "https://id.example.org/oauth2/token"
# For a private issuer CA, uncomment and set the correct path.
# auth.oidc.trustedCaFile = "identity-ca.pem"
```

**Migration difference.** Official frpc has `auth.oidc.insecureSkipVerify`. rfrpc rejects `true`. Remove it, use an HTTPS token endpoint and configure the issuer's PEM CA with `auth.oidc.trustedCaFile` if needed. `transport.tls.trustedCaFile` applies to the gateway. rfrps requires nonempty `iss` and `sub` claims. When using `auth.oidc.tokenSource` for an externally supplied token, omit the client-credentials fields.

### TLS

| Connection | Gateway settings | Client settings |
|---|---|---|
| TLS with gateway verification | `transport.tls.force = true` and the gateway's `certFile` and `keyFile` under `transport.tls` | Enable TLS, set `transport.tls.serverName` to a certificate name, then set `transport.tls.trustedCaFile` or `transport.tls.useSystemCa = true`. |
| Mutual TLS | Also set `transport.tls.trustedCaFile` to the issuer of allowed client certificates. This requires client certificates. | Also supply the client's own `transport.tls.certFile` and `transport.tls.keyFile`. Keep each private key on its own host. |

**Gateway difference.** frps v0.72.0 accepts plaintext TCP by default when it has no client CA. rfrps defaults to requiring TLS. Both clients default to TLS. Without a trust source rfrpc warns that gateway identity is unverified. Keep token or OIDC login configured when adding mutual TLS in frp mode. See the [working certificate example](frp.md#try-it-on-one-machine).

### Encryption and compression

Place these options **inside** the client mapping. Keep the tunnel TLS settings at the top level. Changing the service type to `http` has no effect on tunnel TLS.

```toml
transport.useEncryption = false
transport.useCompression = true
```

Both options default to `false`. They enable additional encryption and Snappy compression for this mapping. Match the settings on STCP and SUDP providers and visitors. Use the boolean values above in frp mode. If your application closes its write side before reading the reply, verify that mixed deployments return the entire reply.

## Ports

- **Control and service listeners.** `bindAddr` and `bindPort` select the gateway's control listener. `proxyBindAddr` selects where mapped services listen. The [sample gateway](examples/frp/frps.toml) limits both to loopback.
- **Port policy.** `allowPorts = [{ single = 6000 }, { start = 6100, end = 6199 }]` allows fixed ports or allocation within those ranges. For automatic assignment set `remotePort = 0` on a TCP or UDP mapping, then check the assigned port in status. `maxPortsPerClient` limits the port count.
- **Port reuse.** rfrps shares the control listener with `vhostHTTPPort` or `vhostHTTPSPort` when the address and port match. To share HTTPS with a TCP tunnel, set `transport.tls.disableCustomTLSFirstByte = false` on the client so the gateway can distinguish tunnel TLS from a browser's ClientHello. Start with separate ports if a frontend consumes this marker.

## Transports

**TCP multiplexing.** `transport.tcpMux` defaults to `true` for the whole client. For dedicated TCP connections, set `transport.tcpMux = false` on both ends. Per-service `multiplex` is unavailable in frp mode. To select a wire version, set `transport.wireProtocol` to `"v1"` or `"v2"` in `frpc.toml`.

| Path | Gateway, frps.toml | Client, frpc.toml | Notes |
|---|---|---|---|
| TCP | `bindPort = 7000` | `serverPort = 7000` and `transport.protocol = "tcp"` | Default path. |
| KCP | `kcpBindPort = 7001` | `serverPort = 7001` and `transport.protocol = "kcp"` | Publish UDP 7001. A half-closed standalone rfrp KCP stream expires after 10 seconds without progress. |
| QUIC | `quicBindPort = 7002` | `serverPort = 7002` and `transport.protocol = "quic"` | Publish UDP 7002. QUIC uses its own TLS and streams. |
| WebSocket | TCP listener | `transport.protocol = "websocket"` or `"wss"` | rfrps accepts WSS directly. The tested frps setup used a TLS frontend that forwarded WS. |

### Outbound proxy

Set `transport.proxyURL = "http://127.0.0.1:3128"` in frpc.toml to reach a gateway through a forward proxy. rfrpc uses a nonempty explicit value first, then looks for lowercase `http_proxy`. Supply a port. The supported URL schemes are `http`, `https`, `socks5` and `ntlm`. QUIC sends UDP directly. A KCP proxy path needs a compatible frontend. The `http_proxy` **client plugin** separately exposes a proxy to visitors.

### Connection pooling

To keep extra connections ready for frequent short requests, set these fields before the first TOML table in each file.

| File | Field | Default | Example |
|---|---|---|---|
| `frps.toml` | `transport.maxPoolCount` | `5` | `transport.maxPoolCount = 5` allows up to five spares per client. |
| `frpc.toml` | `transport.poolCount` | `1` | `transport.poolCount = 2` requests two spares. rfrpc accepts up to `373`. |

In frp mode, each rfrp program treats `0` as its default for these fields. Use `pool_count` only in native mode.

## Bandwidth

Add the following inside one mapping. Use a `KB` or `MB` suffix. Choose `"client"` or `"server"` for the enforcement point. The default is `"client"`. Compression may change the byte count at each end.

```toml
transport.bandwidthLimit = "2MB"
transport.bandwidthLimitMode = "client"
```

## Load balancing

Set the same random `GUIDE_GROUP` on the participating clients. Replace the sample mapping with the block below. Configure a second member under another name, e.g. `guide-b`, pointing at a second backend. Keep the remote port, group and key identical.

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

**Gateway difference.** TCP, HTTP, HTTPS and TCPMUX groups have been tested. For HTTP groups, frps v0.72.0 retains the first member's access and header policy. rfrps rejects a new member with conflicting rules. Match the domain, location, group key, credentials, Host rewrite and header rules before adding a member. Test with a distinct response from each backend.

### Health checks

The TCP check above tests whether the backend accepts connections. To check application readiness, change `healthCheck.type` to `"http"` and add `healthCheck.path = "/ready"`. Return a 2xx response there. Repeated failures withdraw the mapping. A passing check allows registration again.

**Redirect difference.** In a same-host redirect to another port, frpc v0.72.0 forwarded configured probe headers. rfrpc removes them when the scheme, host or port changes. If the final endpoint requires credentials, it may return 401 or 403. Use a same-origin health endpoint and check `rfrpc st guide-a -H --mode frp -c frpc.toml`.

### Source addresses

For HTTP, check [forwarded headers](frp-examples.md#http-routing). For a TCP backend that understands the PROXY protocol, set `transport.proxyProtocolVersion = "v2"` inside the mapping. Enable decoding at the backend before changing the proxy. Otherwise the extra header becomes application data. rfrpc also supports `"v1"`. On UDP it prepends a header only to the first datagram per source, and v1 reports `UNKNOWN`.

## Embedded SDKs

Use `Client::start_frp` in `rfrp-client` or `Gateway::load_frp` in `rfrp-server` with an frp configuration. Poll `gateway.serve_network()` to accept connections after loading. See the [client example](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/README.md#run-the-frp-demo) and [gateway example](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/README.md#run-the-frp-demo). Both require TLS and a nonempty token or OIDC. The client must also verify the gateway certificate. Use a copy of the configuration without web or monitoring listeners. The embedded client excludes Store and VirtualNet. The embedded gateway excludes SSH. Use standalone processes for those features.

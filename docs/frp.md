# Running with frp

[Overview](../README.md) · [简体中文](frp_zh.md) · [Mapping examples](frp-examples.md) · [Settings and operations](frp-settings.md) · [Feature compatibility](#frp-feature-compatibility) · [Native configuration](configuration.md)

This guide pairs **rfrp v0.3.0** with **official frp v0.72.0**. Pass `--mode frp` to the Rust processes and use frp configuration files. Match authentication, transport and ports on both ends. The default frp control port is 7000. Native mode uses port 7443 and its own Connection Keys, automatic certificates and `[[services]]`.

| Deployment | Gateway | Client |
|---|---|---|
| Replace the client | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| Replace the gateway | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| Replace both and keep the frp configuration | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

## Before you switch

Back up both frp files before switching. If you replace only the gateway, keep using the existing frpc settings. If you replace the client, check the TLS and authentication options below first.

| Check | frp v0.72.0 | What to do in rfrp frp mode |
|---|---|---|
| [Tunnel TLS](frp-settings.md#tls) | frpc enables TLS by default. frps can also accept plaintext unless configured to require TLS. | rfrps requires TLS by default. Check older clients for `transport.tls.enable = false`. Set a trusted CA and a matching server name in rfrpc. |
| [OIDC](frp-settings.md#oidc) | frpc exposes a switch to skip verification of the token endpoint. | rfrpc rejects the bypass. Configure the identity provider's CA separately from the gateway CA. |
| [Management](frp-settings.md#management) | The dashboard can listen on all interfaces with plain HTTP. Client status uses the web API. | A non-loopback rfrps dashboard requires TLS and credentials. rfrpc can query local status without a web port. |
| [HTTP routes](frp-examples.md#http-routing) | frps extends a supplied `X-Forwarded-For` chain and uses the first HTTP group member's policy. | rfrps starts the header with the immediate peer address and rejects conflicting group policies. Review reverse proxies and group rules. |
| [Private services](frp-examples.md#xtcp) | XTCP can fall back to an STCP visitor. | rfrpc needs IPv4 for direct XTCP connections. Configure STCP fallback where direct access may fail. |
| [Plugins](frp-examples.md#plugins) | The client runs local adapters. Server plugins can request changes during registration. | Check supported SOCKS5 commands and HTTPS backend trust in rfrpc. rfrps limits which fields a callback may change. |

For a new deployment, start with the [local example](#try-it-on-one-machine). For an existing deployment, check the [migration and rollback steps](#using-existing-files) and the [58-feature table](#frp-feature-compatibility). See the [frp v0.72.0 examples](https://github.com/fatedier/frp/blob/v0.72.0/README.md#example-usage) for the original settings.

## Try it on one machine

Use OpenSSL and a local HTTP service on port 8080. The sample binds both the control port and the mapped port to loopback. For separate hosts, change the listening addresses on the gateway and the server address on the client. Use a certificate for the gateway name and restrict access to the intended sources.

Copy [frps.toml](examples/frp/frps.toml) and [frpc.toml](examples/frp/frpc.toml) into a new private directory. Run the remaining commands from there. If port 8080 is free, you can start this test backend in a separate terminal. Only the `public` subdirectory is served.

```sh
mkdir public
printf 'Hello through frp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
```

Generate a test secret and a short-lived certificate in a POSIX shell. Keep existing deployments’ credentials intact.

```sh
umask 077
set -C  # Do not overwrite an existing token.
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
transport.wireProtocol = "v2"

[[proxies]]
name = "web"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = 6000
```

Start both processes from the same directory for this test. On separate hosts, give the client only its configuration, the token and the trusted CA or certificate. Keep the private key on the gateway. The example uses wire v2. For an endpoint that only supports v1, set `transport.wireProtocol` to `"v1"`.

Validate the configuration for each Rust endpoint you plan to run. Pick one row from the table above and start the gateway before the client.

```sh
rfrps --mode frp verify -c frps.toml
rfrpc --mode frp verify -c frpc.toml
```

The response should come from the application on port 8080.

```sh
curl -fsS http://127.0.0.1:6000/
```

The sample backend returns `Hello through frp`. With the sample file, rfrpc uses local IPC for status. From the same operating system account, either command below queries the mapping. When replacing the gateway instead, run `rfrps proxy 6000` on its host.

```sh
rfrpc --mode frp -c frpc.toml st -n web -j
rfrpc status --name web --config=frpc.toml --mode=frp -j
```

When troubleshooting XTCP, `rfrpc -c frpc.toml nathole -l 127.0.0.1:0 discover --help` shows the discovery options offline. For a live probe, use your own STUN endpoints and a local address that can reach them. With the `nathole` command, `-l` selects the probe socket.

## Using existing files

Keep a copy of the original configuration, included files, credentials and Store before switching. [Configuration files](frp-settings.md#configuration-files) covers templates, environment variables and INI migration. Review [authentication](frp-settings.md#authentication) if you use OIDC or a token helper.

To pin the compatibility target, save this optional wrapper as `launch.toml` and run `rfrpc -c launch.toml`. For the gateway, use `config_file = "frps.toml"` and `rfrps -c launch.toml`. Keep the raw frp settings in the referenced file. Start from the same working directory when using relative paths.

```toml
# The wrapper schema and the upstream compatibility target have separate versions.
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### Dynamic mappings in frp mode

Set `store.path = "frpc.store"` at the top of `frpc.toml` to use the frp Store format and management API. Paths are relative to `frpc.toml`. At startup `rfrpc --mode frp` checks the destination and warns if writes are restricted. Existing readable mappings still load. Use a [writable directory mount](docker.md#startup-write-check). Native `store_file` uses a separate format. Use a different file for each mode.

### Check before rolling back

Standard frp fields can be shared. Fields such as `rfrpLocalStatus` and `rfrpVhostTLS` belong only in the file read by the corresponding Rust process. Before returning to frpc or frps, check the **raw files** you intend to use.

```sh
rfrpc --mode frp verify --upstream -c frpc.toml
rfrps --mode frp verify --upstream -c frps.toml
```

This read-only check compares field names with frp v0.72.0. The client also checks included files, disabled routes and Store entries. A report such as `main.rfrpLocalStatus` identifies an extension even when its value is `false`. Remove the field from the rollback copy. For a security setting such as `rfrpBackendCAFile`, arrange equivalent verification before switching.

Run `frpc verify -c frpc.toml` or `frps verify -c frps.toml` with the actual target binary. Stop the replaced process, wait for the port to be free, start the original binary and repeat a real request. Field checks alone cannot confirm endpoint identity, route selection or backend access.

## frp feature compatibility

[Proxies and visitors](#proxies-and-visitors) · [Client plugins](#client-plugins) · [Authentication and transport](#authentication-and-transport) · [Traffic and configuration](#traffic-and-configuration) · [Management and extensions](#management-and-extensions) · [Unsupported features](#unsupported-features) · [IPv6 and UDP](#ipv6-and-udp)

Against **official frp v0.72.0**, rfrp in `--mode frp` **supports 51 of 58 features and partially supports 7**. All eight proxy types passed tests with either the client or the gateway replaced. The table includes v0.2.0 test results for unchanged features.

- **Supported** covers the feature as described. **Partial** indicates a known feature or platform limitation. The [six unsupported cases](#unsupported-features) are listed separately under their parent features and do not add to the total. Select a feature name for its settings, examples or limits.
- **Both directions** means tests covered `rfrpc → frps` and `frpc → rfrps`. **All roles** covers the provider, visitor and gateway. Client plugins run on the client, so official `frpc` still runs the plugin when only the gateway changes.
- Tests ran in Linux amd64 Docker containers. Selected cases also ran Windows GNU x86_64 binaries under Wine 10. Results apply to the scenarios listed. **Untested** means the status comes from the implementation without a dedicated runtime test for that scenario.

### Proxies and visitors

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| A01 | [TCP](frp-examples.md#ssh-over-tcp) | Supported | Tested · Both directions | Fixed ports, concurrent streams, port conflicts, reconnection and port release. |
| A02 | [UDP](frp-examples.md#udp-and-dns) | Supported | Tested · Both directions | Multiple senders, empty datagrams and replies to the correct sender. See [IPv6 and UDP](#ipv6-and-udp) for size limits. |
| A03 | [HTTP](frp-examples.md#http-routing) | Supported | Tested · Both directions | Route by domain, path or user. Includes Basic authentication, header rewriting and WebSocket upgrades. |
| A04 | [HTTPS](frp-examples.md#https) | Supported | Tested · Both directions | SNI routing includes wildcard domains. The backend handles TLS for passthrough. |
| A05 | [TCPMUX](frp-examples.md#tcpmux) | Supported | Tested · Both directions | Share a port via HTTP/1.x CONNECT, with authentication or passthrough. rfrps checks a password even when no username is set. |
| A06 | [STCP](frp-examples.md#stcp-and-sudp) | Supported | Tested · All roles | Private TCP relay. Tests cover cross-user access, invalid secrets and key rotation. |
| A07 | [SUDP](frp-examples.md#stcp-and-sudp) | Supported | Tested · All roles | Private UDP relay. Tests cover mixed v1/v2 links, sender isolation and [reverse-order replies](#ipv6-and-udp). |
| A08 | [XTCP](frp-examples.md#xtcp) | Supported | Tested · All roles | Direct QUIC and KCP connections over IPv4. If direct access fails, a configured STCP visitor can relay the connection. Without one the request may time out. |
| A09 | [NAT discovery and traversal](frp-examples.md#xtcp) | Partial | Tested · All roles | Tests cover STUN and modes 0–4. rfrp uses IPv4 candidates and a different port selection strategy. Direct connection rates can differ. |
| A10 | [VirtualNet](frp-examples.md#virtualnet) | Partial | Tested · Linux | Linux TUN tests used IPv4 and IPv6 virtual addresses over IPv4. macOS is untested. Windows has no TUN implementation. |
| A11 | [SSH tunnel gateway](frp-examples.md#ssh-gateway) | Partial | Tested · OpenSSH | Standalone rfrps handles TCP, HTTP, HTTPS, TCPMUX and STCP with token or public key authentication. Host private keys must be unencrypted. |

### Client plugins

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| A12 | [`http2http`](frp-examples.md#client-plugins) | Supported | Tested · Both directions | Forward to HTTP backends. Tests cover Host rewriting, HTTP/1.1 and optional h2c. |
| A13 | [`http2https`](frp-examples.md#https) | Supported | Tested · Both directions | Forward to HTTPS backends. Set `rfrpBackendCAFile` in rfrpc to enable backend certificate verification. |
| A14 | [`https2http`](frp-examples.md#https) | Supported | Tested · Both directions | Terminate TLS at the client and forward to HTTP. Tests include HTTP/2 requests and h2c backends. |
| A15 | [`https2https`](frp-examples.md#https) | Supported | Tested · Both directions | Terminate TLS at the client and create a new HTTPS connection. As with `http2https`, backend identity verification is off by default. |
| A16 | [`http_proxy`](frp-examples.md#client-plugins) | Supported | Tested · Both directions | HTTP, absolute HTTPS URLs, CONNECT and Basic authentication. The plugin connects directly to the destination. |
| A17 | [`socks5`](frp-examples.md#client-plugins) | Supported | Tested · Both directions | TCP CONNECT with hostnames or IPv4/IPv6 addresses and optional credentials. See [unsupported features](#unsupported-features). |
| A18 | [`static_file`](frp-examples.md#static-files) | Supported | Tested · Both directions | Serve files through TCP or HTTP mappings. Tests cover range and conditional requests. |
| A19 | [`unix_domain_socket`](frp-examples.md#unix-sockets) | Supported | Tested · Linux | Requires a Unix client. Tests cover TCP, HTTP and HTTPS to Unix stream sockets, including Linux abstract addresses. |
| A20 | [`tls2raw`](frp-examples.md#client-plugins) | Supported | Tested · Both directions | The client completes TLS before forwarding a plaintext stream. Supports PROXY v1/v2. |
| A21 | [`virtual_net`](frp-examples.md#virtualnet) | Supported | Tested · Linux | Link virtual hosts via STCP or XTCP. The visitor selects the host with `destinationIP`. VirtualNet platform limits apply. |

### Authentication and transport

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| B01 | [Login and reconnection](frp-settings.md#reconnection-and-logs) | Supported | Tested · Both directions | Tests cover login rejection, reconnection and session takeover. Takeover closes connections owned by the old session. |
| B02 | [Proxy lifecycle](frp-settings.md#reload) | Supported | Tested · Both directions | Register, remove, recreate and retry rejected mappings. Existing TCP streams can drain after removal. |
| B03 | [Work connections and pooling](frp-settings.md#connection-pooling) | Supported | Tested · Both directions | Tests cover prewarming, on-demand connections, replenishment and cleanup. Rust endpoints cap the pool target at 373. |
| B04 | [Heartbeats and timeouts](frp-settings.md#reconnection-and-logs) | Supported | Tested · Both directions | Ping/Pong, additional authentication, timeout on silence and recovery. |
| B05 | [TCP and stream multiplexing](frp-settings.md#transports) | Supported | Tested · Both directions | `transport.tcpMux` selects yamux or separate connections. Both passed concurrent stream tests. |
| B06 | [KCP](frp-settings.md#transports) | Supported | Tested · Both directions | Tested with and without multiplexing. A half-closed standalone KCP stream expires after 10 seconds without progress. |
| B07 | [QUIC](frp-settings.md#transports) | Supported | Tested · Both directions | Uses QUIC’s own TLS and bidirectional streams. UDP goes directly to the gateway, bypassing `transport.proxyURL`. |
| B08 | [WebSocket and WSS](frp-settings.md#transports) | Supported | Tested · Both directions | rfrps accepts WSS directly. Tests against official frps used a frontend to terminate TLS and forward WS. |
| B09 | [Gateway dialing and proxies](frp-settings.md#outbound-proxy) | Supported | Tested · Both directions | Tests cover custom DNS, source binding, the `http_proxy` environment variable, HTTP(S), SOCKS5 and NTLMv2. KCP proxying needs a compatible frontend. |
| B10 | [Wire protocol v1](frp-settings.md#transports) | Supported | Tested · Both directions | Tests cover 18 message types in both directions, rejection of truncated input and end-to-end forwarding. |
| B11 | [Wire protocol v2](frp-settings.md#transports) | Supported | Tested · Both directions | Set `transport.wireProtocol = "v2"`. Tests cover TCP, KCP, QUIC, WS and WSS. |
| B12 | [UDP encoding](#ipv6-and-udp) | Supported | Tested · Both directions | v1 caps datagrams at 7,400 bytes. v2 `binary-v1` was tested up to 65,507 bytes. See [datagram limits](#ipv6-and-udp). |
| B13 | [TLS and mutual TLS](frp-settings.md#tls) | Supported | Tested · Both directions | rfrps requires TLS by default. For rfrpc to verify the gateway, set `transport.tls.trustedCaFile` or enable `transport.tls.useSystemCa`. |
| B14 | [Proxy encryption and compression](frp-settings.md#encryption-and-compression) | Supported | Tested · Both directions | Per-proxy encryption and Snappy passed all four on/off combinations. A mixed deployment may lose the final reply after a TCP half-close. |
| B15 | [Token authentication](frp-settings.md#token) | Supported | Tested · Both directions | Tests cover login, `HeartBeats`, `NewWorkConns` and rejection of invalid credentials. |
| B16 | [OIDC](frp-settings.md#oidc) | Supported | Tested · Both directions | Token refresh, signature checks and key rotation. rfrps requires nonempty `iss` and `sub`. rfrpc rejects bypassing TLS verification. |
| B17 | [Credential sources](frp-settings.md#token) | Supported | Tested · Both directions | File and command sources. Commands require `--allow-unsafe=TokenSourceExec`. Windows accepts only `.exe` files. Shutdown tests cover blocked helpers and cleanup. |

### Traffic and configuration

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| C01 | [Port allocation and policy](frp-settings.md#ports) | Supported | Tested · Both directions | Supports `allowPorts`, fixed ports and automatic allocation. Tests cover conflicts, release and reuse. |
| C02 | [Groups and load balancing](frp-settings.md#load-balancing) | Supported | Tested · Both directions | TCP, HTTP, HTTPS and TCPMUX. rfrps rejects new HTTP group members with conflicting authentication or rewrite rules. |
| C03 | [Health checks](frp-settings.md#health-checks) | Supported | Tested · Both directions | TCP and HTTP probes, withdrawal and recovery. rfrpc strips configured probe headers on cross-origin redirects. |
| C04 | [Bandwidth limits](frp-settings.md#bandwidth) | Supported | Tested · Both directions | Tested on both the client and gateway for TCP, UDP, HTTP and HTTPS. Compression can change the byte count at each end. |
| C05 | [Source addresses](frp-settings.md#source-addresses) | Supported | Tested · Both directions | Supports PROXY v1/v2. UDP adds the header only to the first datagram per source. v1 sends `UNKNOWN` for UDP. |
| C06 | [Names, metadata and annotations](frp-settings.md#names-and-metadata) | Supported | Tested · Both directions | User prefixes, `metadatas`, `annotations` and cross-user access via `serverUser`. |
| C07 | [Formats and validation](frp-settings.md#configuration-files) | Partial | Tested · Both endpoints | TOML, YAML, JSON and legacy INI migration. Complex YAML keys, custom tags and very large numbers can behave differently. |
| C08 | [Templates and includes](frp-settings.md#environment-variables-and-includes) | Partial | Tested · Both endpoints | Environment variables, range functions and `includes` are tested. Some Go template `printf` formats and slice capacities differ. |
| C09 | [Configuration directories and CLI setup](frp-settings.md#configuration-files) | Supported | Tested · Client | Run multiple instances, a single proxy or a visitor. rfrpc exits with code 1 for a missing directory or a directory containing only invalid files. |
| C10 | [Client hot reload](frp-settings.md#reload) | Supported | Tested · Client | Reload proxies, visitors and STUN settings. Use `rfrpc reload --dns` to update the resolver. Login, transport and management changes require a restart. |
| C11 | [Dynamic Store](frp-settings.md#store) | Supported | Tested · Client | Create, list, update and delete entries. rfrpc rejects duplicate names of the same kind. Persistence needs a [writable directory](#dynamic-mappings-in-frp-mode). |
| C12 | [Logs and diagnostics](frp-settings.md#reconnection-and-logs) | Supported | Tested · Both endpoints | Tests cover rotation, archive recovery, field locations and redaction. Error text and exit codes can differ from frp. |

### Management and extensions

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| D01 | [Client CLI](frp-settings.md#status) | Supported | Tested · Client | Status filters, reload, stop and NAT discovery. rfrpc adds commands such as `st` and `info`. |
| D02 | [Gateway status](frp-settings.md#status) | Supported | Tested · Gateway | Tested frp management queries. Local commands include `rfrps status`, `rfrps proxies` and `rfrps conn`. |
| D03 | [Client web UI and API](frp-settings.md#client-web-interface) | Supported | Partly tested | Tested status, configuration reads and writes, reload and Store operations. Custom assets must use same-origin scripts. |
| D04 | [Gateway web UI and API](frp-settings.md#gateway-dashboard) | Supported | Partly tested | Tested client, proxy and traffic queries from the frp dashboard, plus rfrp’s own read-only console. |
| D05 | [Traffic counters](frp-settings.md#monitoring) | Supported | Tested · Both directions | Tests cover payload counters and ownership after recreating a mapping. Encoded work bytes exclude outer transport overhead. |
| D06 | [Monitoring and diagnostics](frp-settings.md#monitoring) | Partial | Tested · Both endpoints | Prometheus, `/healthz` and selected pprof endpoints. CPU profiles and symbol lookup were tested on Linux amd64. See [runtime differences](#unsupported-features). |
| D07 | [Server HTTP plugins](frp-examples.md#gateway-plugins) | Supported | Tested · Gateway | All six callbacks were tested. rfrps rejects changes to authenticated identity, work connection ownership, and the name or type of a registering proxy. |
| D08 | [Embedded client and gateway](frp-settings.md#embedded-sdks) | Partial | Tested · Rust hosts | The Rust crates `rfrp-client` and `rfrp-server` require TLS and either a nonempty token or OIDC. The client also requires a trusted gateway CA. |

### Unsupported features

| Related ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| `A09` | XTCP traversal over IPv6 | Unsupported | Untested | Direct candidates are IPv4 only. Virtual IPv6 addresses in VirtualNet do not change the underlying network. |
| `A10` | VirtualNet on Windows clients | Unsupported | Untested | rfrpc provides a TUN backend only on Linux and macOS. |
| `A11` | Options on SSH authorized key lines | Unsupported | Rejection tested | rfrps rejects keys with options. Keep the original authorization file intact and use a dedicated key list for the gateway. |
| `A17` | SOCKS5 BIND and UDP ASSOCIATE | Unsupported | Rejection tested | The plugin rejects both commands. Use a UDP or SUDP mapping for datagrams. |
| `D06` | Go runtime profiles | Unsupported | Rejection tested | `heap` and `allocs` return 404. With profiling enabled, `goroutine` and `trace` return 501. |
| `D08` | Web, metrics and other standalone features in frp-mode SDKs | Unsupported | Untested | Embedded mode does not open web or metrics listeners. The client excludes Store and VirtualNet. The gateway excludes the SSH listener. |

### IPv6 and UDP

**Multiple gateway IPs.** In frp mode, set `proxyBindAddr` to a specific local IP if callers require replies from that address. A wildcard listener can reply from another IP. A single sender contacting two gateway IPs on the same port can share one UDP association with official `frpc` on both v1 and v2. For separate associations per destination, see [native UDP forwarding](configuration.md#udp-forwarding).

**IPv6 on multiple interfaces.** UDP and SUDP distinguish link-local addresses by interface. Replies reach the correct sender even when two links both use `fe80::a` and source port `45678`.

**Large packet timeouts.** Set `udpPacketSize` on both ends to accommodate your application's datagrams. When mixing v1 and v2, choose a size both ends accept. Packets above either limit are dropped.

If only bursts of large packets time out, reduce the packet size or send rate. On the Linux receiver, check whether `Udp6RcvbufErrors` in `/proc/net/snmp6` keeps rising. Simultaneous 65,507-byte SUDP datagrams have caused packet loss in both mixed and all-frp deployments.

## More examples

| Task | rfrp instructions for frp mode |
|---|---|
| Map a port or a hostname | [SSH and TCPMUX](frp-examples.md#ssh-over-tcp) · [HTTP](frp-examples.md#http-routing) · [DNS](frp-examples.md#udp-and-dns) · [HTTPS](frp-examples.md#https) |
| Give selected clients access | [STCP and SUDP](frp-examples.md#stcp-and-sudp) · [XTCP](frp-examples.md#xtcp) · [VirtualNet](frp-examples.md#virtualnet) |
| Configure a deployment | [Files and templates](frp-settings.md#configuration-files) · [TLS](frp-settings.md#tls) · [Transports](frp-settings.md#transports) · [Load balancing](frp-settings.md#load-balancing) |
| Operate a deployment | [Web and CLI](frp-settings.md#management) · [Monitoring](frp-settings.md#monitoring) · [Reload](frp-settings.md#reload) · [Rollback](#check-before-rolling-back) |

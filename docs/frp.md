# Running with frp

[Overview](../README.md) · [简体中文](frp_zh.md) · [Feature compatibility](#frp-feature-compatibility) · [Native configuration](configuration.md) · [frp v0.72.0 usage reference](upstream/frp-v0.72.0.md)

Add `--mode frp` to each Rust process that talks to an official frp endpoint. Keep your existing frp configuration and match the authentication, transport and ports on both ends. Native Connection Keys, automatic certificates and `[[services]]` use a different protocol. You can change both the native port 7443 and the frp port 7000.

| Deployment | Gateway | Client |
|---|---|---|
| Replace the client | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| Replace the gateway | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| Replace both and keep the frp configuration | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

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

The sample backend returns `Hello through frp`. On rfrpc v0.2.0 with local status enabled, the following two forms query the same mapping. When testing the other replacement direction, run `rfrps proxy 6000` on the Rust gateway.

```sh
rfrpc --mode frp -c frpc.toml st -n web -j
rfrpc status --name web --config=frpc.toml --mode=frp -j
```

When troubleshooting XTCP, `rfrpc -c frpc.toml nathole -l 127.0.0.1:0 discover --help` shows the discovery options offline. For a live probe, use your own STUN endpoints and a local address that can reach them. With the `nathole` command, `-l` selects the probe socket.

## Using existing files

- Raw frp files can use TOML, YAML, JSON or legacy INI. See `rfrpc help migrate` and `rfrps help migrate` for INI conversion options. Back up the original files in a separate directory.
- To pin the compatibility target, save the following wrapper as `launch.toml` and use `rfrpc -c launch.toml`. For the gateway, change `config_file` to `frps.toml` and use `rfrps -c launch.toml`. Check all relative paths against the working directory of the process.
- Keep token or OIDC authentication in frp mode. Use separate credentials for web management. Setting `transport.tls.force` requires TLS on the gateway. The client still needs to verify the trust root and server name.
- **OIDC token endpoint.** rfrpc v0.2.0 rejects `auth.oidc.insecureSkipVerify = true`. Remove that setting, use an HTTPS URL for `auth.oidc.tokenEndpointURL` and set `auth.oidc.trustedCaFile` to your identity provider's PEM CA bundle if it uses a private CA. The gateway certificate has a separate trust setting under `transport.tls`. Check the result with `rfrpc --mode frp verify -c frpc.toml`.
- Test a real request and inspect `rfrps proxies`, `rfrps conn` or your existing frp management interface. To roll back, stop the replacement endpoint, confirm its ports are free and restart the original program with its original files.
- If your deployment uses `tokenSource.type = "exec"`, add `--allow-unsafe=TokenSourceExec` to the Rust process that runs the helper, including during verification. Offline verification checks the configuration without running the helper. If the client is still waiting for a startup token, Ctrl+C or SIGTERM cancels the command.

```toml
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### Dynamic mappings in frp mode

Set `store.path = "frpc.store"` at the top of `frpc.toml` to use the frp Store format and management API. Paths are relative to `frpc.toml`. At startup `rfrpc --mode frp` checks the destination and warns if writes are restricted. Existing readable mappings still load. Use a [writable directory mount](docker.md#startup-write-check). Native `store_file` uses a separate format. Use a different file for each mode.

## frp feature compatibility

[Proxies and visitors](#proxies-and-visitors) · [Client plugins](#client-plugins) · [Authentication and transport](#authentication-and-transport) · [Traffic and configuration](#traffic-and-configuration) · [Management and extensions](#management-and-extensions) · [Unsupported features](#unsupported-features) · [IPv6 and UDP](#ipv6-and-udp)

Against **official frp v0.72.0**, rfrp v0.2.0 in `--mode frp` **supports 51 of 58 features and partially supports 7**. All eight proxy types passed tests with either the client or the gateway replaced. Earlier releases may differ.

- **Supported** covers the feature as described. **Partial** indicates a known feature or platform limitation. The [six unsupported cases](#unsupported-features) are listed separately under their parent features and do not add to the total.
- **Both directions** means tests covered `rfrpc → frps` and `frpc → rfrps`. **All roles** covers the provider, visitor and gateway. Client plugins run on the client, so official `frpc` still runs the plugin when only the gateway changes.
- Tests ran in Linux amd64 Docker containers. Selected cases also ran Windows GNU x86_64 binaries under Wine 10. Results apply to the scenarios listed. **Untested** means the status comes from the implementation without a dedicated runtime test for that scenario.

### Proxies and visitors

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| A01 | TCP | Supported | Tested · Both directions | Fixed ports, concurrent streams, port conflicts, reconnection and port release. |
| A02 | UDP | Supported | Tested · Both directions | Multiple senders, empty datagrams and replies to the correct sender. See [IPv6 and UDP](#ipv6-and-udp) for size limits. |
| A03 | HTTP | Supported | Tested · Both directions | Route by domain, path or user. Includes Basic authentication, header rewriting and WebSocket upgrades. |
| A04 | HTTPS | Supported | Tested · Both directions | SNI routing includes wildcard domains. The backend handles TLS for passthrough. |
| A05 | TCPMUX | Supported | Tested · Both directions | Share a port via HTTP/1.x CONNECT, with authentication or passthrough. rfrps checks a password even when no username is set. |
| A06 | STCP | Supported | Tested · All roles | Private TCP relay. Tests cover cross-user access, invalid secrets and key rotation. |
| A07 | SUDP | Supported | Tested · All roles | Private UDP relay. Tests cover mixed v1/v2 links, sender isolation and [reverse-order replies](#ipv6-and-udp). |
| A08 | XTCP | Supported | Tested · All roles | Direct QUIC and KCP connections over IPv4. If direct access fails, a configured STCP visitor can relay the connection. Without one the request may time out. |
| A09 | NAT discovery and traversal | Partial | Tested · All roles | Tests cover STUN and modes 0–4. rfrp uses IPv4 candidates and a different port selection strategy. Direct connection rates can differ. |
| A10 | VirtualNet | Partial | Tested · Linux | Linux TUN tests used IPv4 and IPv6 virtual addresses over IPv4. macOS is untested. Windows has no TUN implementation. |
| A11 | SSH tunnel gateway | Partial | Tested · OpenSSH | Standalone rfrps handles TCP, HTTP, HTTPS, TCPMUX and STCP with token or public key authentication. Host private keys must be unencrypted. |

### Client plugins

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| A12 | `http2http` | Supported | Tested · Both directions | Forward to HTTP backends. Tests cover Host rewriting, HTTP/1.1 and optional h2c. |
| A13 | `http2https` | Supported | Tested · Both directions | Forward to HTTPS backends. Set `rfrpBackendCAFile` in rfrpc to enable backend certificate verification. |
| A14 | `https2http` | Supported | Tested · Both directions | Terminate TLS at the client and forward to HTTP. Tests include HTTP/2 requests and h2c backends. |
| A15 | `https2https` | Supported | Tested · Both directions | Terminate TLS at the client and create a new HTTPS connection. As with `http2https`, backend identity verification is off by default. |
| A16 | `http_proxy` | Supported | Tested · Both directions | HTTP, absolute HTTPS URLs, CONNECT and Basic authentication. The plugin connects directly to the destination. |
| A17 | `socks5` | Supported | Tested · Both directions | TCP CONNECT with hostnames or IPv4/IPv6 addresses and optional credentials. See [unsupported features](#unsupported-features). |
| A18 | `static_file` | Supported | Tested · Both directions | Serve files through TCP or HTTP mappings. Tests cover range and conditional requests. |
| A19 | `unix_domain_socket` | Supported | Tested · Linux | Requires a Unix client. Tests cover TCP, HTTP and HTTPS to Unix stream sockets, including Linux abstract addresses. |
| A20 | `tls2raw` | Supported | Tested · Both directions | The client completes TLS before forwarding a plaintext stream. Supports PROXY v1/v2. |
| A21 | `virtual_net` | Supported | Tested · Linux | Link virtual hosts via STCP or XTCP. The visitor selects the host with `destinationIP`. VirtualNet platform limits apply. |

### Authentication and transport

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| B01 | Login and reconnection | Supported | Tested · Both directions | Tests cover login rejection, reconnection and session takeover. Takeover closes connections owned by the old session. |
| B02 | Proxy lifecycle | Supported | Tested · Both directions | Register, remove, recreate and retry rejected mappings. Existing TCP streams can drain after removal. |
| B03 | Work connections and pooling | Supported | Tested · Both directions | Tests cover prewarming, on-demand connections, replenishment and cleanup. Rust endpoints cap the pool target at 373. |
| B04 | Heartbeats and timeouts | Supported | Tested · Both directions | Ping/Pong, additional authentication, timeout on silence and recovery. |
| B05 | TCP and stream multiplexing | Supported | Tested · Both directions | `transport.tcpMux` selects yamux or separate connections. Both passed concurrent stream tests. |
| B06 | KCP | Supported | Tested · Both directions | Tested with and without multiplexing. A half-closed standalone KCP stream expires after 10 seconds without progress. |
| B07 | QUIC | Supported | Tested · Both directions | Uses QUIC’s own TLS and bidirectional streams. UDP goes directly to the gateway, bypassing `transport.proxyURL`. |
| B08 | WebSocket and WSS | Supported | Tested · Both directions | rfrps accepts WSS directly. Tests against official frps used a frontend to terminate TLS and forward WS. |
| B09 | Gateway dialing and proxies | Supported | Tested · Both directions | Tests cover custom DNS, source binding, the `http_proxy` environment variable, HTTP(S), SOCKS5 and NTLMv2. KCP proxying needs a compatible frontend. |
| B10 | Wire protocol v1 | Supported | Tested · Both directions | Tests cover 18 message types in both directions, rejection of truncated input and end-to-end forwarding. |
| B11 | Wire protocol v2 | Supported | Tested · Both directions | Set `transport.wireProtocol = "v2"`. Tests cover TCP, KCP, QUIC, WS and WSS. |
| B12 | UDP encoding | Supported | Tested · Both directions | v1 caps datagrams at 7,400 bytes. v2 `binary-v1` was tested up to 65,507 bytes. See [datagram limits](#ipv6-and-udp). |
| B13 | TLS and mutual TLS | Supported | Tested · Both directions | rfrps requires TLS by default. For rfrpc to verify the gateway, set `transport.tls.trustedCaFile` or enable `transport.tls.useSystemCa`. |
| B14 | Proxy encryption and compression | Supported | Tested · Both directions | Per-proxy encryption and Snappy passed all four on/off combinations. A mixed deployment may lose the final reply after a TCP half-close. |
| B15 | Token authentication | Supported | Tested · Both directions | Tests cover login, `HeartBeats`, `NewWorkConns` and rejection of invalid credentials. |
| B16 | OIDC | Supported | Tested · Both directions | Token refresh, signature checks and key rotation. rfrps requires nonempty `iss` and `sub`. rfrpc [rejects bypassing TLS verification](#using-existing-files). |
| B17 | Credential sources | Supported | Tested · Both directions | File and command sources. Commands require `--allow-unsafe=TokenSourceExec`. Windows accepts only `.exe` files. Shutdown tests cover blocked helpers and cleanup. |

### Traffic and configuration

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| C01 | Port allocation and policy | Supported | Tested · Both directions | Supports `allowPorts`, fixed ports and automatic allocation. Tests cover conflicts, release and reuse. |
| C02 | Groups and load balancing | Supported | Tested · Both directions | TCP, HTTP, HTTPS and TCPMUX. rfrps rejects new HTTP group members with conflicting authentication or rewrite rules. |
| C03 | Health checks | Supported | Tested · Both directions | TCP and HTTP probes, withdrawal and recovery. rfrpc strips configured probe headers on cross-origin redirects. |
| C04 | Bandwidth limits | Supported | Tested · Both directions | Tested on both the client and gateway for TCP, UDP, HTTP and HTTPS. Compression can change the byte count at each end. |
| C05 | Source addresses | Supported | Tested · Both directions | Supports PROXY v1/v2. UDP adds the header only to the first datagram per source. v1 sends `UNKNOWN` for UDP. |
| C06 | Names, metadata and annotations | Supported | Tested · Both directions | User prefixes, `metadatas`, `annotations` and cross-user access via `serverUser`. |
| C07 | Formats and validation | Partial | Tested · Both endpoints | TOML, YAML, JSON and legacy INI migration. Complex YAML keys, custom tags and very large numbers can behave differently. |
| C08 | Templates and includes | Partial | Tested · Both endpoints | Environment variables, range functions and `includes` are tested. Some Go template `printf` formats and slice capacities differ. |
| C09 | Configuration directories and CLI setup | Supported | Tested · Client | Run multiple instances, a single proxy or a visitor. rfrpc exits with code 1 for a missing directory or a directory containing only invalid files. |
| C10 | Client hot reload | Supported | Tested · Client | Reload proxies, visitors and STUN settings. Use `rfrpc reload --dns` to update the resolver. Login, transport and management changes require a restart. |
| C11 | Dynamic Store | Supported | Tested · Client | Create, list, update and delete entries. rfrpc rejects duplicate names of the same kind. Persistence needs a [writable directory](#dynamic-mappings-in-frp-mode). |
| C12 | Logs and diagnostics | Supported | Tested · Both endpoints | Tests cover rotation, archive recovery, field locations and redaction. Error text and exit codes can differ from frp. |

### Management and extensions

| ID | Feature | Support | Test coverage | Scope and limitations |
|---|---|---|---|---|
| D01 | Client CLI | Supported | Tested · Client | Status filters, reload, stop and NAT discovery. rfrpc adds commands such as `st` and `info`. |
| D02 | Gateway status | Supported | Tested · Gateway | Tested frp management queries. Local commands include `rfrps status`, `rfrps proxies` and `rfrps conn`. |
| D03 | Client web UI and API | Supported | Partly tested | Tested status, configuration reads and writes, reload and Store operations. Custom assets must use same-origin scripts. |
| D04 | Gateway web UI and API | Supported | Partly tested | Tested client, proxy and traffic queries from the frp dashboard, plus rfrp’s own read-only console. |
| D05 | Traffic counters | Supported | Tested · Both directions | Tests cover payload counters and ownership after recreating a mapping. Encoded work bytes exclude outer transport overhead. |
| D06 | Monitoring and diagnostics | Partial | Tested · Both endpoints | Prometheus, `/healthz` and selected pprof endpoints. CPU profiles and symbol lookup were tested on Linux amd64. See [runtime differences](#unsupported-features). |
| D07 | Server HTTP plugins | Supported | Tested · Gateway | All six callbacks were tested. rfrps rejects changes to authenticated identity, work connection ownership, and the name or type of a registering proxy. |
| D08 | Embedded client and gateway | Partial | Tested · Rust hosts | The Rust crates `rfrp-client` and `rfrp-server` require TLS and either a nonempty token or OIDC. The client also requires a trusted gateway CA. |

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

**Link-local addresses.** Senders on two isolated IPv6 links both used `fe80::a` and source port `45678`. UDP and SUDP distinguished the senders by interface. Each reply reached the right sender even when the backend replied in reverse order.

**Bursts can still drop large datagrams.** When both links sent 65,507-byte SUDP datagrams at once, the receive queue overflowed in both mixed and all-frp deployments. IPv6 reassembly succeeded, but Linux recorded a rise in `Udp6RcvbufErrors` and one datagram never reached the backend. The follow-up test sent the second large datagram after the first reached the backend. The backend still waited for both before replying in reverse order. Five deployments ran three times each, plus six all-frp controls. All 168 echoes passed without retransmission, changes to production sockets or system buffer tuning.

**Deployment guidance.** Set `udpPacketSize` on both ends for the datagrams your application sends. Encoding, address headers and frame capacity also limit the payload. On mixed v1/v2 links, datagrams that exceed the next hop’s capacity are dropped. If only large bursts time out, try smaller datagrams and check whether `Udp6RcvbufErrors` in `/proc/net/snmp6` increases on the receiving host.

## Find an upstream example

| Task | frp reference |
|---|---|
| Forward UDP, HTTP or HTTPS | [UDP example](upstream/frp-v0.72.0.md#forward-dns-query-requests) · [HTTP example](upstream/frp-v0.72.0.md#accessing-internal-web-services-with-custom-domains-in-lan) · [HTTPS](upstream/frp-v0.72.0.md#enable-https-for-a-local-https-service) |
| Use private services and visitors | [STCP](upstream/frp-v0.72.0.md#expose-your-service-privately) · [XTCP](upstream/frp-v0.72.0.md#p2p-mode) |
| Configure authentication and transport | [Token and OIDC](upstream/frp-v0.72.0.md#authenticating-the-client) · [TLS](upstream/frp-v0.72.0.md#tls) · [QUIC](upstream/frp-v0.72.0.md#support-quic-protocol) |
| Manage backends | [Load balancing](upstream/frp-v0.72.0.md#load-balancing) · [Health checks](upstream/frp-v0.72.0.md#service-health-check) · [Client plugins](upstream/frp-v0.72.0.md#client-plugins) |

The bundled reference describes upstream frp. rfrp has its own dashboard and diagnostics and omits Go runtime emulation. Check the plugins, platform and version your deployment needs.

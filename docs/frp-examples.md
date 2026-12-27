# frp compatibility proxy examples

[简体中文](frp-examples_zh.md) · [frp overview](frp.md) · [Settings & operations](frp-settings.md) · [58-feature matrix](frp.md#frp-feature-compatibility)

Keep the connection, authentication and TLS settings from the [single-machine setup](frp.md#try-it-on-one-machine). Try one scenario at a time. Replace `[[proxies]]` in the provider’s `frpc.toml`. Put `[[visitors]]` in a separate `visitor.toml` with its own copy of the connection settings. Gateway options and `[[httpPlugins]]` belong in `frps.toml`. Put top-level fields before the first table in each file. Only the relevant Rust endpoint accepts fields marked as rfrp extensions.

[SSH](#ssh-over-tcp) · [TCPMUX](#tcpmux) · [HTTP](#http-routing) · [UDP](#udp-and-dns) · [Unix sockets](#unix-sockets) · [Static files](#static-files) · [HTTPS](#https) · [STCP/SUDP](#stcp-and-sudp) · [XTCP](#xtcp) · [Plugins](#plugins) · [SSH gateway](#ssh-gateway) · [VirtualNet](#virtualnet)

## SSH over TCP

Expose private SSH port `22` on gateway port `6000` (included in `allowPorts`), then connect with `ssh -p 6000 dev@<GATEWAY_IP>`:

```toml
[[proxies]]
name = "build-shell"
type = "tcp"
localIP = "127.0.0.1"
localPort = 22
remotePort = 6000
```

## TCPMUX

Multiplex multiple SSH servers over one gateway port using HTTP `CONNECT` (add `tcpmuxHTTPConnectPort = 6100` to `frps.toml`):

```toml
[[proxies]]
name = "build-a"
type = "tcpmux"
multiplexer = "httpconnect"
customDomains = ["build-a.test"]
localIP = "127.0.0.1"
localPort = 22
```

Connect with `ssh -o 'ProxyCommand=nc -X connect -x 127.0.0.1:6100 %h %p' dev@build-a.test` (if enabling `CONNECT` auth, set both `httpUser` and `httpPassword`).

## HTTP routing

Add `vhostHTTPPort = 6080` to `frps.toml` and route by hostname and path prefix:

```toml
[[proxies]]
name = "guide"
type = "http"
customDomains = ["guide.test"]     # Or set subDomainHost on frps and subdomain = "guide"
locations = ["/"]                 # Optional path prefixes, e.g. ["/", "/api/"]
localIP = "127.0.0.1"
localPort = 8080
hostHeaderRewrite = "localhost:8080"
# httpUser = "reader"             # Optional HTTP Basic auth
# httpPassword = "REPLACE_ME"
```

Test with `curl -fsSi -H 'Host: guide.test' http://127.0.0.1:6080/`. Note: `rfrps` sets `X-Forwarded-For` to the direct peer IP rather than appending to unverified client headers.

## UDP and DNS

Forward a private UDP service such as a local DNS resolver on port `53` (in Docker, publish `6000/udp` separately):

```toml
[[proxies]]
name = "lab-dns"
type = "udp"
localIP = "127.0.0.1"
localPort = 53
remotePort = 6000
```

Test with `dig @127.0.0.1 -p 6000 example.org A +notcp`. Both peers default to `udpPacketSize = 1500`. For an 8,192-byte datagram, set top-level `udpPacketSize = 9000` in both `frps.toml` and `frpc.toml` and set `transport.wireProtocol = "v2"` on the client. Restart both peers. Payloads above 7,400 bytes require negotiated `binary-v1` support. Switching to v2 alone leaves the packet size unchanged.

## Unix sockets

Forward gateway TCP traffic to a Unix stream socket on a Unix client:

```toml
[[proxies]]
name = "local-api"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "unix_domain_socket"
unixPath = "/tmp/guide.sock"
```

## Static files

Serve a local directory directly from the client without a separate web server:

```toml
[[proxies]]
name = "handbook"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "static_file"
localPath = "./public"
# stripPrefix = "docs"
```

## HTTPS

Add `vhostHTTPSPort = 6443` to `frps.toml` and choose either approach:

1. **SNI passthrough to a TLS backend**:
   ```toml
   [[proxies]]
   name = "secure-guide"
   type = "https"
   customDomains = ["app.example.com"]
   localIP = "127.0.0.1"
   localPort = 8443
   ```
2. **Terminate HTTPS on the client and forward to local HTTP 8080** (replace `localIP`/`localPort` above):
   ```toml
   [proxies.plugin]
   type = "https2http"          # Or "https2https" (rfrpc supports rfrpBackendCAFile verification)
   localAddr = "127.0.0.1:8080"
   crtPath = "site.crt"
   keyPath = "site.key"
   ```

> **Gateway TLS termination is an `rfrps` extension.** Remove `vhostHTTPPort` or set it to `0` in `frps.toml`. Enforce `transport.tls.force = true` and use a nonempty token or OIDC. Configure `[rfrpVhostTLS]` with a dedicated `port`, `serverNames`, `certFile` and `keyFile`. Keep the port separate from `vhostHTTPSPort` and other listeners. Register a plain `http` proxy on the client.

## STCP and SUDP

The gateway opens no public service port. Generate one random `GUIDE_KEY` and securely provision that same value on the provider and visitor. Use a separate `DIRECT_KEY` for XTCP. For a local demo, launch both processes from the same environment. For separate hosts, inject these values using the service manager on each host.

```sh
GUIDE_KEY=$(openssl rand -hex 32) || exit 1
DIRECT_KEY=$(openssl rand -hex 32) || exit 1
export GUIDE_KEY DIRECT_KEY
```

Check the required variables in each launch environment. Configuration validation alone can miss unset secrets. The following STCP example uses a TCP backend.

```sh
: "${GUIDE_KEY:?Set GUIDE_KEY before starting the process}"
```

```toml
# Provider frpc.toml
[[proxies]]
name = "private-guide"
type = "stcp"
secretKey = "{{ .Envs.GUIDE_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

```toml
# Visitor visitor.toml (append after shared connection settings)
[[visitors]]
name = "read-guide"
type = "stcp"
serverName = "private-guide"
secretKey = "{{ .Envs.GUIDE_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
```

With the provider and visitor running, use `curl -fsS http://127.0.0.1:6200/` to test STCP with the local HTTP app.

**SUDP** requires `type = "sudp"` on both ends and a UDP backend. For a DNS service listening on `127.0.0.1:53` on the provider, set `localPort = 53` and run `dig @127.0.0.1 -p 6200 example.org A +notcp` on the visitor.

## XTCP

Establish direct peer-to-peer tunnels (set `natHoleStunServer = "stun.example.com:3478"` at the top of both client files) and keep the STCP pair above (`bindPort = -1` on the STCP visitor) as an automatic `fallbackTo` relay:

```sh
: "${DIRECT_KEY:?Set DIRECT_KEY before starting the process}"
```

```toml
# Provider frpc.toml
[[proxies]]
name = "guide-direct"
type = "xtcp"
secretKey = "{{ .Envs.DIRECT_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

```toml
# Visitor visitor.toml
[[visitors]]
name = "open-guide"
type = "xtcp"
serverName = "guide-direct"
secretKey = "{{ .Envs.DIRECT_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
protocol = "quic"               # Or "kcp"
fallbackTo = "read-guide"
fallbackTimeoutMs = 2000
```

Inspect the active path on `rfrpc` with `rfrpc path -c visitor.toml --mode frp -n open-guide -j`.

## Plugins

### Client plugins

| Plugin | Purpose & notes |
|---|---|
| `http2http` / `http2https` | Forward to HTTP or HTTPS backends (`rfrpc` optionally verifies origin certs via `rfrpBackendCAFile`). |
| `https2http` / `https2https` / `tls2raw` | Terminate visitor TLS on the client and forward HTTP, HTTPS, or raw TCP bytes to `localAddr`. |
| `http_proxy` / `socks5` | Expose an HTTP or SOCKS5 (TCP `CONNECT` only) forward proxy—enable credentials and restrict access. |
| `static_file` / `unix_domain_socket` / `virtual_net` | See [Static files](#static-files), [Unix sockets](#unix-sockets), and [VirtualNet](#virtualnet). |

### Gateway plugins

Register external HTTP admission/webhook plugins in `frps.toml` (`Login`, `NewProxy`, `CloseProxy`, `Ping`, `NewWorkConn`, `NewUserConn`):

```toml
[[httpPlugins]]
name = "port-policy"
addr = "127.0.0.1:9100"
path = "/admit"
ops = ["NewProxy"]
```

## SSH gateway

Enable the SSH gateway on `rfrps --mode frp` to publish mappings with OpenSSH. Use `v0` as the SSH username. Ordinary `frpc` token login and [native SSH public-key forwarding](configuration.md#ssh-reverse-forwarding) are unchanged.

**Public key.** Reuse your gateway host key or create one on the gateway with `ssh-keygen -t ed25519 -N '' -f ssh_host`. On the private host, run `ssh-keygen -t ed25519 -C team -f guide_id` and copy only `guide_id.pub` to the gateway. Add these top-level settings to `frps.toml`, grant port `6000` in `allowPorts` and start or restart the gateway.

```toml
sshTunnelGateway.bindPort = 6022
sshTunnelGateway.privateKeyFile = "ssh_host"
sshTunnelGateway.authorizedKeysFile = "guide_id.pub"   # Standard option-free public key lines
```

With `authorizedKeysFile` set, SSH accepts only authorized keys and never falls back to a password. Use one key per line. A nonempty key comment sets the mapping owner. Before accepting a new host key, compare its fingerprint with `rfrps ssh` on the gateway through a trusted channel. Replace the example address with your gateway.

```sh
ssh -T -o IdentitiesOnly=yes -o ExitOnForwardFailure=yes -i guide_id -p 6022 -R :80:127.0.0.1:8080 v0@203.0.113.10 tcp --proxy_name via-ssh --remote_port 6000
```

**Token (source builds after v0.3.1).** Omit `sshTunnelGateway.authorizedKeysFile`, configure a [nonempty frp token](frp-settings.md#token) and restart the gateway. Verify the host fingerprint, then enter the token at the SSH password prompt. The SSH password limit is 4,096 bytes. Remove `-t` or `--token` from the proxy declaration in older scripts. Prefer public keys for unattended jobs. This login method does not apply to official `frps` or the published rfrp v0.3.1.

```sh
ssh -T -o PreferredAuthentications=password -o ExitOnForwardFailure=yes -p 6022 -R :80:127.0.0.1:8080 v0@203.0.113.10 tcp --proxy_name via-ssh --remote_port 6000
```

Choose one method. The `80` in `-R` identifies the SSH forward. The gateway listens on the port specified by `--remote_port 6000`. Wait for `RemoteAddress` before connecting.

## VirtualNet

Connect two Linux clients over an experimental TUN subnet with TUN privileges. Provision the [same secret](#stcp-and-sudp) on both peers before adding the following blocks to the shared connection settings.

```sh
: "${GUIDE_KEY:?Set GUIDE_KEY before starting the process}"
```

```toml
# Provider frpc.toml
featureGates.VirtualNet = true
virtualNet.address = "10.83.0.1/24"

[[proxies]]
name = "guide-net"
type = "stcp"
secretKey = "{{ .Envs.GUIDE_KEY }}"
transport.useEncryption = true
[proxies.plugin]
type = "virtual_net"
```

```toml
# Visitor visitor.toml
featureGates.VirtualNet = true
virtualNet.address = "10.83.0.2/24"

[[visitors]]
name = "network-peer"
type = "stcp"
serverName = "guide-net"
secretKey = "{{ .Envs.GUIDE_KEY }}"
bindPort = -1
transport.useEncryption = true
[visitors.plugin]
type = "virtual_net"
destinationIP = "10.83.0.1"
```

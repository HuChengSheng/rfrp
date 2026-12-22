# Mapping services in frp mode

[简体中文](frp-examples_zh.md) · [Start here](frp.md) · [Settings and operations](frp-settings.md) · [Feature table](frp.md#frp-feature-compatibility)

Use these examples with **rfrpc → frps** or **frpc → rfrps**. They also work with both Rust programs in `--mode frp`. The reference version is frp v0.72.0. A note marked **rfrpc only** or **rfrps only** applies to the process reading that file.

1. Complete the [local TCP test](frp.md#try-it-on-one-machine) with [frps.toml](examples/frp/frps.toml) and [frpc.toml](examples/frp/frpc.toml). Keep the token, certificate and transport settings.
2. Try **one section at a time**. Replace the sample `[[proxies]]` block in frpc.toml. Put any gateway settings in frps.toml. Put top-level client settings before the first `[[proxies]]` or `[[visitors]]`.
3. Verify each changed file, restart the gateway if it changed, then start the client using the [commands for your pair](frp.md). Run probes on the gateway host unless a visitor is specified. The base files bind to loopback. For clients on other hosts, change the listening and gateway addresses as described in the local test.

[SSH](#ssh-over-tcp) · [TCPMUX](#tcpmux) · [HTTP](#http-routing) · [UDP](#udp-and-dns) · [Unix sockets](#unix-sockets) · [Files](#static-files) · [HTTPS](#https) · [STCP/SUDP](#stcp-and-sudp) · [XTCP](#xtcp) · [Plugins](#plugins) · [SSH gateway](#ssh-gateway) · [VirtualNet](#virtualnet)

## SSH over TCP

Use this mapping when a client is already installed next to an SSH daemon. The gateway's sample `allowPorts` already permits 6000.

```toml
[[proxies]]
name = "build-shell"
type = "tcp"
localIP = "127.0.0.1"
localPort = 22
remotePort = 6000
```

Run `ssh -p 6000 dev@127.0.0.1` with an account on the backend. Verify the **backend** host key. To open a mapping using only OpenSSH on the private host, see the [SSH gateway](#ssh-gateway).

## TCPMUX

For two SSH servers on one gateway port, add `tcpmuxHTTPConnectPort = 6100` to frps.toml. Keep `tcpmuxPassthrough` disabled so the gateway consumes the HTTP CONNECT request. Each client can publish its own target name.

```toml
[[proxies]]
name = "build-a"
type = "tcpmux"
multiplexer = "httpconnect"
customDomains = ["build-a.test"]
localIP = "127.0.0.1"
localPort = 22

[[proxies]]
name = "build-b"
type = "tcpmux"
multiplexer = "httpconnect"
customDomains = ["build-b.test"]
localIP = "127.0.0.1"
localPort = 2222
```

With OpenBSD netcat, use the destination hostname in the CONNECT request. Change `build-a.test` to `build-b.test` to select the second service. A plain SSH connection to 6100 lacks the routing information.

```sh
ssh -o 'ProxyCommand=nc -X connect -x 127.0.0.1:6100 %h %p' dev@build-a.test
```

**Gateway difference.** Set both the TCPMUX username and password. With an empty username, frps v0.72.0 skips CONNECT authentication but rfrps still checks a configured password. Use TCPMUX for routing by CONNECT target. To share a tunnel across connections, configure [TCP multiplexing](frp-settings.md#transports).

## HTTP routing

Add `vhostHTTPPort = 6080` to frps.toml. Keep the test backend on port 8080. This mapping serves only the requested hostname and path prefix.

```toml
[[proxies]]
name = "guide"
type = "http"
customDomains = ["guide.test"]
locations = ["/"]
localIP = "127.0.0.1"
localPort = 8080
hostHeaderRewrite = "localhost:8080"
requestHeaders.set.X-Entry = "guide"
responseHeaders.set.X-Route = "guide"
```

```sh
curl -fsSi -H 'Host: guide.test' http://127.0.0.1:6080/
```

Look for `X-Route: guide` and the test page. The incoming Host selects the mapping before the gateway rewrites it for the backend.

| Task | Change | How to check |
|---|---|---|
| URL routing | Add a second HTTP mapping for the same domain with a different name, `locations = ["/api/"]` and another local port. | The longest matching prefix wins. The backend still receives `/api/`. |
| Subdomain | Set `subDomainHost = "lab.test"` on the gateway. Replace `customDomains` with `subdomain = "guide"` on the client. | Send `Host: guide.lab.test`. Reserve the suffix for subdomains and set up wildcard DNS. |
| Basic authentication | Set `httpUser` and `httpPassword` inside the mapping. Use HTTPS for remote access. | Expect 401 without credentials. Use `curl -u reader` to prompt for the password if the user is `reader`. |
| Request and response headers | Use `requestHeaders.set` for the backend and `responseHeaders.set` for the visitor. | Inspect the backend log and the response separately. |

**Source addresses.** frps v0.72.0 appends the peer to the incoming `X-Forwarded-For` chain. rfrps sets it to the direct peer IP before applying explicit request-header rules. With a reverse proxy in front, this may be the proxy's IP. Check the address seen by the application before moving IP-based access rules. For raw protocols see [PROXY protocol](frp-settings.md#source-addresses).

To reproduce this difference on loopback, use a backend on 8080 that logs request headers. The basic Python file server above does not print those headers. Send this request to the gateway and inspect the **backend log**.

```sh
curl -fsS -H 'Host: guide.test' -H 'X-Forwarded-For: 192.0.2.10' http://127.0.0.1:6080/
```

| Gateway | `X-Forwarded-For` at the backend | `Host` at the backend |
|---|---|---|
| frps v0.72.0 | `192.0.2.10, 127.0.0.1` | `localhost:8080` |
| rfrps in frp mode | `127.0.0.1` | `localhost:8080` |

The request supplied `192.0.2.10`. Treat incoming address headers as untrusted unless your proxy validates them.

## UDP and DNS

To query a resolver listening on the client host's loopback port 53, use the following mapping and run `dig @127.0.0.1 -p 6000 example.org A +notcp`. Replace the name with a local record if the resolver has no Internet access.

```toml
[[proxies]]
name = "lab-dns"
type = "udp"
localIP = "127.0.0.1"
localPort = 53
remotePort = 6000
```

Publish `6000/udp` in Docker. DNS clients that retry over TCP need a separate TCP mapping. Keep the resolver private. In rfrp the wire v1 datagram limit is 7,400 bytes. On v2 the configured `udpPacketSize` and every hop's capacity still matter. See [IPv6 scope and large datagrams](frp.md#ipv6-and-udp).

## Unix sockets

Use a stream socket on the **client** machine in place of `localIP` and `localPort`. If the socket speaks HTTP, test with `curl -fsS http://127.0.0.1:6000/`.

```toml
[[proxies]]
name = "local-api"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "unix_domain_socket"
unixPath = "/tmp/guide.sock"
```

rfrpc needs a Unix host and permission to connect to the socket. Use a dedicated application socket. In a container, the path must be visible inside the client container.

## Static files

Stop the sample HTTP backend. The client can serve its `public` folder directly. Keep credentials outside that folder and run the client from its parent directory.

```toml
[[proxies]]
name = "handbook"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "static_file"
localPath = "./public"
```

Run `curl -fsS http://127.0.0.1:6000/`. The sample index should still be readable. The plugin supports `stripPrefix` and its own `httpUser` and `httpPassword`.

## HTTPS

Add `vhostHTTPSPort = 6443` to frps.toml. Use `localhost` for the local certificate test. For deployment, use a hostname on the site's certificate. The gateway selects the mapping from TLS SNI.

```toml
[[proxies]]
name = "secure-guide"
type = "https"
customDomains = ["localhost"]
localIP = "127.0.0.1"
localPort = 8443
```

**TLS passthrough.** Run a TLS backend on 8443. Its certificate reaches the browser. The gateway's `transport.tls.certFile` secures a separate connection to the tunnel client.

**Local HTTP backend.** To use the original HTTP service on 8080, replace the two `local` fields above with this plugin block. Provision a separate client-side site certificate and key. Keep the gateway private key on the gateway.

```toml
[proxies.plugin]
type = "https2http"
localAddr = "127.0.0.1:8080"
crtPath = "site.crt"
keyPath = "site.key"
```

```sh
curl -fsS --resolve localhost:6443:127.0.0.1 --cacert site.crt https://localhost:6443/
```

Use the site's issuing CA for `--cacert` or the self-signed test certificate. To re-encrypt the backend hop, use `https2https` with a TLS target.

**Backend verification.** By default, the `http2https` and `https2https` plugins in frpc v0.72.0 and rfrpc do not verify the backend certificate. In rfrpc, add `rfrpBackendCAFile = "origin-ca.pem"` under `[proxies.plugin]` to enable verification. Match the hostname in `localAddr` to the backend certificate. This field is specific to rfrpc.

**rfrps only.** To terminate TLS on the gateway, use an `http` mapping and leave `vhostHTTPPort` disabled. Set `port`, `serverNames`, `certFile` and `keyFile` under `[rfrpVhostTLS]`. Use a dedicated port, enforced tunnel TLS and a nonempty token or OIDC. An official frpc can still publish the HTTP mapping.

## STCP and SUDP

Run a second client as a visitor. Copy only the common client settings above `[[proxies]]` into `visitor.toml`. Keep the backend on 8080. Generate a private service key once with `openssl rand -hex 32` and set it as `GUIDE_KEY` in the environment of both clients before verification and startup. Keep it separate from the gateway token.

**Provider · frpc.toml**

```toml
[[proxies]]
name = "private-guide"
type = "stcp"
secretKey = "{{ .Envs.GUIDE_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

**Visitor · visitor.toml**

```toml
[[visitors]]
name = "read-guide"
type = "stcp"
serverName = "private-guide"
secretKey = "{{ .Envs.GUIDE_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
```

Start `rfrpc --mode frp -c visitor.toml` or `frpc -c visitor.toml`. Run `curl -fsS http://127.0.0.1:6200/` **on the visitor**. No public mapping on 6200 is needed. For different `user` values, set `allowUsers` on the provider and `serverUser` on the visitor.

For **SUDP**, change both types to `sudp` and point the provider to a UDP backend such as port 53. Query the visitor with `dig @127.0.0.1 -p 6200 example.org A +notcp`. The visitor tracks each UDP sender separately.

## XTCP

Keep the STCP pair above. On its visitor change `bindPort` to `-1` so it only handles fallback. Give both clients a reachable `natHoleStunServer` such as `"stun.lab.test:3478"` at the top level. Replace the example hostname with your own STUN endpoint. Set a second shared random key in `DIRECT_KEY`. Append the following blocks.

```toml
# frpc.toml
[[proxies]]
name = "guide-direct"
type = "xtcp"
secretKey = "{{ .Envs.DIRECT_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

```toml
# visitor.toml
[[visitors]]
name = "open-guide"
type = "xtcp"
serverName = "guide-direct"
secretKey = "{{ .Envs.DIRECT_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
protocol = "quic"
fallbackTo = "read-guide"
fallbackTimeoutMs = 2000
```

`serverName` identifies the provider. `fallbackTo` names the **local STCP visitor**. Retry the same curl request. A successful response alone cannot tell you which path was used. On rfrpc check `rfrpc path -c visitor.toml --mode frp -n open-guide -j`.

**Client difference.** rfrpc supports QUIC and KCP for direct connections over IPv4. NAT candidate selection differs from frpc. Without a configured fallback, a failed direct connection can time out. **rfrpc only** — `rfrpRelayOnly = true` on the XTCP visitor requires an enabled STCP fallback and skips discovery and direct connections.

## Plugins

### Client plugins

Use one `[proxies.plugin]` under its mapping. When frpc stays in place, its installed version determines plugin behavior. For rfrpc, see the [tested plugin list](frp.md#client-plugins).

| Plugin | Use and limits in rfrpc |
|---|---|
| `http2http`, `http2https` | Set `localAddr` to the HTTP or HTTPS origin. The latter supports `rfrpBackendCAFile` for certificate validation. |
| `https2http`, `https2https` | Terminate site TLS on the client. Use `crtPath` and `keyPath` as in [HTTPS](#https). |
| `tls2raw` | Terminate TLS and pass bytes to `localAddr`. Use this for protocols other than HTTP. |
| `http_proxy`, `socks5` | Restrict who can reach the proxy. SOCKS5 supports TCP CONNECT only. BIND and UDP ASSOCIATE are rejected. |
| `static_file`, `unix_domain_socket`, `virtual_net` | See [files](#static-files), [local sockets](#unix-sockets) and [VirtualNet](#virtualnet). |

### Gateway plugins

If a policy service is already listening on the gateway, add a callback to frps.toml. Register only the operations it handles.

```toml
[[httpPlugins]]
name = "port-policy"
addr = "127.0.0.1:9100"
path = "/admit"
ops = ["NewProxy"]
```

frp callbacks can accept, reject or request changes. rfrps supports `Login`, `NewProxy`, `CloseProxy`, `Ping`, `NewWorkConn` and `NewUserConn`. It rejects changes to an authenticated identity, work connection ownership or a registering proxy's name or type. If a plugin renames mappings, move that naming rule into the client file before switching gateways.

## SSH gateway

This route uses an OpenSSH client in place of frpc. Stop the sample tunnel client to free 6000. Add these fields to frps.toml. Create a dedicated, unencrypted host key `ssh_host` on the gateway. Keep the user key `guide_id` on the SSH client and copy only its public key to the gateway.

```toml
sshTunnelGateway.bindPort = 6022
sshTunnelGateway.privateKeyFile = "ssh_host"
sshTunnelGateway.authorizedKeysFile = "guide_id.pub"
```

For a local test, create both keys in the private working directory, start the gateway, then compare its host fingerprint before accepting the connection.

```sh
ssh-keygen -t ed25519 -f ssh_host -N '' -C gateway
ssh-keygen -t ed25519 -f guide_id -C guide
ssh-keygen -lf ssh_host.pub
```

```sh
ssh -T -o IdentitiesOnly=yes -o ExitOnForwardFailure=yes -i guide_id -p 6022 \
  -R :80:127.0.0.1:8080 v0@127.0.0.1 tcp --proxy_name via-ssh --remote_port 6000
```

Keep the SSH session open. Use `curl -fsS http://127.0.0.1:6000/` on the gateway. The public mapping uses `--remote_port`. The `:80:` argument is part of the SSH forwarding declaration.

**Gateway difference.** Standalone rfrps accepts TCP, HTTP, HTTPS, TCPMUX and STCP declarations. frps v0.72.0 reads an authorized key even when it has options and discards those options. rfrps rejects such lines and duplicate keys. A plain key's comment supplies the user. Create a dedicated key file and preserve the system's `authorized_keys` restrictions.

With no `privateKeyFile`, both gateways can generate a host key. The default path is `.autogen_ssh_key` in the working directory. Persist it across restarts to keep the same host fingerprint.

## VirtualNet

frp v0.72.0 labels VirtualNet **Alpha** and disables it by default. Both projects target Linux and macOS. rfrpc recognizes `VirtualNet` as its only feature gate. The gate enables a TUN interface on the clients. The gateway needs no virtual address. Use a subnet that does not overlap existing routes, two hosts with TUN access and a shared service key as in [STCP](#stcp-and-sudp).

```toml
# Provider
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
# Visitor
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

From the visitor, check that you can reach `10.83.0.1`. Linux TUN has been tested. macOS is unverified and the Windows client is unsupported. XTCP still requires IPv4 for direct connections even with virtual IPv6 addresses.

# Running with frp

[Overview](../README.md) · [简体中文](frp_zh.md) · [Native configuration](configuration.md) · [frp v0.72.0 usage reference](upstream/frp-v0.72.0.md)

Add `--mode frp` to each Rust process that talks to an official frp endpoint. Keep your existing frp configuration and match the authentication, transport and ports on both ends. Native Connection Keys, automatic certificates and `[[services]]` use a different protocol. You can change both the native port 7443 and the frp port 7000.

| Deployment | Gateway | Client |
|---|---|---|
| Replace the client | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| Replace the gateway | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| Replace both and keep the frp configuration | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

## Try it on one machine

Use a private directory on a machine with OpenSSL and a test web service listening on loopback port 8080. The example binds both the control port and the mapped port to loopback. Start each process in a separate terminal. For a network deployment, choose the gateway interfaces, set the client’s gateway address, supply a certificate for that name and restrict access to the intended sources.

Generate a test secret and a short-lived certificate in a POSIX shell. Keep existing deployments’ credentials intact.

```sh
umask 077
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
curl http://127.0.0.1:6000/
```

## Using existing files

- Raw frp files can use TOML, YAML, JSON or legacy INI. See `rfrpc help migrate` and `rfrps help migrate` for INI conversion options. Back up the original files in a separate directory.
- To pin the compatibility target, save the following wrapper as `launch.toml` and use `rfrpc -c launch.toml`. For the gateway, change `config_file` to `frps.toml` and use `rfrps -c launch.toml`. Check all relative paths against the working directory of the process.
- Keep token or OIDC authentication in frp mode. Use separate credentials for web management. Setting `transport.tls.force` requires TLS on the gateway. The client still needs to verify the trust root and server name.
- Test a real request and inspect `rfrps proxies`, `rfrps conn` or your existing frp management interface. To roll back, stop the replacement endpoint, confirm its ports are free and restart the original program with its original files.

```toml
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### Dynamic mappings in frp mode

Set `store.path = "frpc.store"` at the top of `frpc.toml` to use the frp Store format and management API. Paths are relative to `frpc.toml`. At startup `rfrpc --mode frp` checks the destination and warns if writes are restricted. Existing readable mappings still load. Use a [writable directory mount](docker.md#startup-write-check). Native `store_file` uses a separate format. Use a different file for each mode.

## Find an upstream example

| Task | frp reference |
|---|---|
| Forward UDP, HTTP or HTTPS | [UDP example](upstream/frp-v0.72.0.md#forward-dns-query-requests) · [HTTP example](upstream/frp-v0.72.0.md#accessing-internal-web-services-with-custom-domains-in-lan) · [HTTPS](upstream/frp-v0.72.0.md#enable-https-for-a-local-https-service) |
| Use private services and visitors | [STCP](upstream/frp-v0.72.0.md#expose-your-service-privately) · [XTCP](upstream/frp-v0.72.0.md#p2p-mode) |
| Configure authentication and transport | [Token and OIDC](upstream/frp-v0.72.0.md#authenticating-the-client) · [TLS](upstream/frp-v0.72.0.md#tls) · [QUIC](upstream/frp-v0.72.0.md#support-quic-protocol) |
| Manage backends | [Load balancing](upstream/frp-v0.72.0.md#load-balancing) · [Health checks](upstream/frp-v0.72.0.md#service-health-check) · [Client plugins](upstream/frp-v0.72.0.md#client-plugins) |

The bundled reference describes upstream frp. rfrp has its own dashboard and diagnostics and omits Go runtime emulation. Check the plugins, platform and version your deployment needs.

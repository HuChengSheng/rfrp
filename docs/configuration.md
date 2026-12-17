# Native configuration

[Overview](../README.md) · [简体中文](configuration_zh.md) · [Usage](usage.md) · [frp configuration](frp.md)

Start with the [two-command setup](../README.md#quick-start) to get working TOML files. This reference also gives a complete pair of **loopback-only** files for a single machine. The native gateway and client must agree on authentication and TLS settings.

## File selection

- `-c FILE` selects one existing file. Running either program without a path searches the working directory for its own name with the extension `.toml`, `.yaml`, `.yml` or `.json`. If two candidates exist, choose one explicitly.
- Only a missing configuration triggers setup. Keep invalid files for repair. An empty or unreadable file will not be replaced. On Unix, use a directory owned by you or root that other users cannot write to.
- File-based credentials and TLS paths are relative to the configuration file. For new mappings from the CLI, `--key-file` records a resolved path. Use a persistent path that survives restarts.
- On first run, the CLI creates TOML. Existing YAML and JSON files can be loaded with `-c`. Edit those formats directly. The shortcut for overriding mappings and `--save` require TOML.

## Gateway

For this local example, create a fresh private directory. In a POSIX shell with Python 3, generate the secret **once**, before starting either program. The command overwrites `connection.key` if it exists. For separate machines, transfer the same key securely.

```sh
umask 077
python3 -c "import secrets; print(secrets.token_urlsafe(32))" > connection.key
```

Save this as `rfrps.toml`. Both listeners stay on the local machine. To accept remote clients, change the address in `listen`. To allow other machines to reach a mapped port, change `proxy_bind` separately.

```toml
mode = "native"
listen = "127.0.0.1:7443"
proxy_bind = "127.0.0.1"

[auth]
method = "token"
token_file = "connection.key"
allow_ports = ["6000", "6010-6015"]

[transport]
encryption = "required"
compression = "auto"
pool_count = 4
```

| Setting | Behavior |
|---|---|
| `listen` | Control and work connections. Defaults to `0.0.0.0:7443`. |
| `proxy_bind` | Address for mapped services. Defaults to all IPv4 interfaces. Use `127.0.0.1` behind a local reverse proxy. |
| `auth.allow_ports` | Strings containing ports or inclusive ranges. The generated file allows 1024–65535. An empty list allows none. Control, active dashboard and occupied ports are unavailable. |
| `transport.pool_count` | Maximum number of prewarmed work connections per client. The gateway default is 4. Values range from 0 to 16. |

## Client

Save this as `rfrpc.toml` alongside the key. For two machines, set `server` to the reachable gateway address. The destination in `target` is resolved from the client.

```toml
mode = "native"
server = "127.0.0.1:7443"
client_id = "studio"
local_status = true
local_reload = true
dynamic_services = true

[auth]
method = "token"
token_file = "connection.key"

[transport]
compression = "auto"
pool_count = 1

[[services]]
name = "web"
type = "tcp"
listen = ":6000"
target = "127.0.0.1:8080"
```

| Setting | Behavior |
|---|---|
| `client_id` | Stable identifier in token mode. Give each concurrent client its own ID. Use 1–64 ASCII letters, digits, dots, underscores or hyphens. An ID alone grants no access. |
| `local_status` | Enables local status queries. Defaults to true. |
| `local_reload` | Allows local reload requests. Requires local status. The quick start enables it when it saves a new configuration. |
| `dynamic_services` | Allows service additions and removals on reload. Requires local reload. |
| `transport.pool_count` | Number of standby connections requested by this client. Defaults to 1 and is capped by the gateway. |
| `services` | Up to 64 services per session. Each name and gateway port must be unique. Use a separate `[[services]]` table for each mapping. |
| `services.listen` | The requested TCP port on the gateway, for example `":6000"`. |
| `services.target` | Destination reachable from the client, such as `"127.0.0.1:8080"`. For IPv6 use `"[::1]:8080"`. |

Run both checks, then start `rfrps` and `rfrpc` in separate terminals. A successful check validates the local files. Port availability and the peer’s credentials are checked at runtime.

```sh
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

## Connection Key and TLS

- Set either `auth.token` or `auth.token_file`. An automatically generated key encodes 32 random bytes as 43 unpadded Base64URL characters. On Unix, restrict the key file or any configuration containing the key to the owner, for example with `chmod 600`. Never commit the key.
- In native token mode the control and work channels require TLS 1.3. The peers verify a shared secret using SCRAM-SHA-256-PLUS bound to each TLS connection. All holders of the same key share trust and port permissions. Replace the key on both ends and restart them to rotate it.
- When `[tls]` is absent in token mode, the gateway generates a 90-day certificate and private key in memory. It checks hourly and rotates with 30 days remaining. Restarting generates a new leaf. Clients store no certificate or fingerprint. The Connection Key remains valid across rotations.
- For independent device credentials, use the existing mutual TLS workflow. See `rfrps id init --help`, `rfrpc id req --help` and `rfrps id issue --help`. Keep the CA private key with the issuer. Device grants and native token authentication are separate configurations.

### Your own gateway certificate

In the gateway file, append this table. Supply a valid certificate and its matching key.

```toml
[tls]
mode = "file"
cert_file = "gateway.crt"
key_file = "gateway.key"
```

In the client file, set `server_name = "gateway.example.com"` at the top level, before any table. Substitute a name covered by the certificate. Append the following table, with the trusted certificate or issuing CA at the indicated path.

```toml
[tls]
mode = "file"
ca_file = "gateway.crt"
```

For a public CA, replace `ca_file` with `use_system_ca = true`. Use file mode on both ends. Restart the relevant process after updating a file in this mode. The automatic certificate timer never modifies your files.

## Compression

Set `transport.compression` to `"auto"`, `"on"` or `"off"`. A service can override the client setting with `compression` in its own table. With both ends on auto, only services marked `compressible = true` use compression. Leave already compressed or sensitive mixed data unmarked. Conflicting on and off settings reject registration. A gateway requiring compression also rejects an unmarked auto service.

## Dashboard and credentials

Open `/` or `/console/` on the gateway and sign in with your management credentials. Use the account menu to sign out. **Remember username** stores only your username in this browser. If your session expires, signing in again returns you to the same console view. The default setup creates only `admin`. An explicitly configured read-only account uses the same form.

The session lasts 12 hours from sign-in, even when automatic refresh is active. Set `session_minutes = 720` under the existing `[web]` table to change the lifetime in minutes (1–10080). For an rfrps gateway in frp mode use `webServer.rfrpSessionMinutes`. This extension is specific to rfrps. A gateway restart invalidates all sessions. The browser cookie applies only to the console API. Scripts using HTTP Basic authentication on management endpoints continue to work.

When using a reverse proxy, preserve the original Host and scheme and forward the Origin header. Use HTTPS on both sides of the proxy for remote access. After eight failed form submissions from one source in a minute, allow a minute before trying again.

The generated file contains a `[web]` table with `enabled = true`, `listen = "127.0.0.1:7500"`, `user = "admin"` and a salted Argon2id `password_hash`. The example above omits this table and starts without the dashboard. Use `rfrps --no-web` for a first run without web access.

The dashboard has separate credentials. Use `rfrps admin reset -c rfrps.toml` for a generated administrator hash and restart the gateway. In a non-interactive session collect the password from `.rfrps-admin-reset`. For access beyond loopback, set `web.cert_file` and `web.key_file` for HTTPS, require credentials and limit network access. The tunnel’s temporary certificate is separate from the dashboard certificate.

# Native configuration for rfrp 0.1.1

[Overview](../README.md) · [简体中文](configuration_zh.md) · [Installation and CLI](usage.md) · [Docker](docker.md) · [frp mode](frp.md)

Use **`rfrps.toml`** on the gateway and **`rfrpc.toml`** beside the private service. The client dials the gateway. The gateway opens each authorized TCP port. Visitors connect to that port using the application’s own protocol. For UDP, domain routing, STCP, XTCP or a peer running frp, use the [frp configuration guide](frp.md).

[Gateway](#gateway) · [Client](#client) · [Services](#services) · [Plugins](#plugins) · [Transport](#transport) · [Authentication](#connection-key-and-tls) · [Device grants](#device-grants) · [Dashboard](#dashboard-and-credentials) · [Logs](#logs) · [Reload](#reload)

## Run the sample pair

For automatic setup see [Quick start](../README.md#quick-start). For a manual setup, download the commented [rfrps.toml](examples/rfrps.toml) and [rfrpc.toml](examples/rfrpc.toml) into a **new private directory**. Both bind to loopback in this example. These are the same files used below. The examples are available on the main branch even when an older release archive lacks them.

```sh
mkdir -m 700 rfrp-local && cd rfrp-local
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/examples
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"
# Create a fresh key once. Exclusive creation protects an existing key.
umask 077
python3 -c "import secrets; open('connection.key', 'x').write(secrets.token_urlsafe(32))"
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

Run each line in its own terminal in that directory. Use an existing HTTP service on port 8080 or serve a separate empty directory as shown. Never serve the folder containing the key.

```sh
# Terminal 1. Skip if you already have an app on 8080.
mkdir public && python3 -m http.server 8080 --bind 127.0.0.1 --directory public
# Terminal 2
rfrps -c rfrps.toml
# Terminal 3
rfrpc -c rfrpc.toml
# Terminal 4
rfrps proxies -p 6000
curl -fsS http://127.0.0.1:6000/
```

For separate hosts, copy the **same** key securely to both hosts. Change `listen` on the gateway to a reachable IP and `server` on the client to that address and port. Set `proxy_bind` separately to control who can reach the mapped service. The Connection Key authenticates tunnel peers. Protect the application separately.

## File selection

- `-c FILE` loads an existing file. With no arguments each program checks its own basename in the working directory, with `.toml`, `.yaml`, `.yml` or `.json` extensions. Multiple matches require `-c`. An empty, unreadable or invalid file stops startup. Use a private directory owned by the service user or root.
- First use without a file creates `rfrps.toml` on the gateway. On the client, run `rfrpc -s HOST -m 6000:8080` to create `rfrpc.toml` after registration. Save and shortcut overrides use TOML. Native input is UTF-8, up to 4 MiB. Unknown fields are rejected.
- Place root keys before the first table header. A dotted field such as `auth.method` means `method` under `[auth]`. Each `[[services]]` starts a new mapping. Relative credential, certificate and static directory paths start at the configuration directory. Relative log paths start at the process working directory.

| Both files | Default | Meaning |
|---|---|---|
| `schema_version` | `1` | Integer. The only supported native schema version. |
| `mode` | `"native"` | Use `"frp"` only with a [launch file](frp.md) containing `[compat]`. Use `--mode frp` for a raw frp file. |

## Gateway

[rfrps.toml](examples/rfrps.toml) · [Device example](examples/mtls/rfrps.toml)

| Root key | Default | Example and effect |
|---|---|---|
| `listen` | `"0.0.0.0:7443"` | TCP control and work listener. Use a local IP and port, e.g. `"[::]:7443"`. |
| `proxy_bind` | `"0.0.0.0"` | IP only. `"127.0.0.1"` restricts every mapping to a local caller such as a reverse proxy. |
| `gateway_ca_file` | Unset | mTLS issuer bundle to verify the gateway leaf if devices and gateway use different CAs. |
| `auto_reload_tls` | `false` | mTLS only. Check the configured files about every 5 s. Adopt a later expiry with identical names, trust roots and issuers. |
| `disconnect_on_device_expiry` | `false` | mTLS only. `true` closes active sessions at device certificate expiry. New handshakes always check validity. |
| `accept_backend_reports` | `false` | Requires an explicit `[tls]`. Allow per-service reports about private TCP targets. Keep off unless operators need this data. |
| `grants` | `[]` | Device grants. An empty list admits no devices. Omit in token mode. |

## Client

[rfrpc.toml](examples/rfrpc.toml) · [Device example](examples/mtls/rfrpc.toml)

| Root key | Default | Example and effect |
|---|---|---|
| `server` | Required | Gateway `host:port`, e.g. `"edge.example.net:7443"` or `"[::1]:7443"`. Only the `-s` shortcut adds a missing port. |
| `client_id` | Required for token | Stable identifier, 1–64 ASCII letters, digits, `.`, `_` or `-`. Quick setup creates one. Use a unique value per client. Omit for device grants. |
| `server_name` | Host from `server` | DNS name or IP covered by the gateway certificate in file or mTLS mode. Automatic token TLS uses its own name. Omit for plaintext. |
| `local_status` | `true` | Allow same-user local status and info queries. |
| `local_reload` | `false` | Requires `local_status`. Permit local target changes. Quick setup enables it when saving a new file. |
| `dynamic_services` | `false` | Requires `local_reload`. Add, remove, move or change compression of services. Quick setup enables it for new saved files. |
| `dynamic_plugins` | `false` | Requires `local_reload`. Change plugin type, credentials or settings. Add `dynamic_services` for new services. |
| `dynamic_pool` | `false` | Requires `local_reload`. Change the client's requested standby count on reload. |
| `dynamic_pool_limit` | `false` | Accept a live change of the gateway pool cap. Every connected client must opt in. |
| `dynamic_compression` | `false` | Accept a live gateway compression change. Every connected client must opt in. |
| `dynamic_ports` | `false` | Suspend unauthorized ports instead of rejecting the batch. A restored device grant can reactivate suspended ports. |
| `reload_ca_on_reconnect` | `false` | mTLS only. Re-read the CA file before a new login. A failed read causes a retry. |
| `auto_renew_device` | `false` | mTLS only. Accept a verified replacement device certificate and reconnect. The certificate location must be writable. |
| `services` | `[]` | Up to 64 mappings per session. An empty list opens no application ports. |

## Services

Repeat `[[services]]` in `rfrpc.toml`. The following table shows two **alternative** port spellings. Use one per service.

| Field | Default | Meaning |
|---|---|---|
| `services.name` | Required | Unique within the session, 1–128 UTF-8 bytes, no control characters. Use it in `rfrpc status web`. |
| `services.type` | `"tcp"` | The only native mapping type. An HTTP bridge still runs over TCP. |
| `services.listen` | Required unless `port` is set | `":6000"` requests gateway port 6000. IP comes from `proxy_bind`. |
| `services.port` | Alias of `listen` | Integer `6000` or string `":6000"`. Use a unique, authorized port in 1–65535. |
| `services.target` | Required for direct TCP and bridges | Destination as seen by the client, e.g. `"127.0.0.1:8080"` or `"[::1]:8080"`. Omit for static files and forward proxies. |
| `services.compression` | Inherit | `"auto"`, `"on"` or `"off"`. An explicit value overrides the client default. |
| `services.compressible` | `false` | Set `true` on compressible data such as public text. Avoid compressing secrets mixed with untrusted input. |
| `services.report_backend` | `false` | Direct TCP only, with explicit `[tls]`. The gateway must also set `accept_backend_reports`. May disclose the target address. |
| `services.plugin` | None | One optional table per service. It belongs to the most recent `[[services]]`. |

## Plugins

Choose **one** example to replace the `[[services]]` block of the sample client. Keep the gateway bound to loopback for these examples. Each one uses the same gateway port.

### HTTP bridges

```toml
[[services]]
name = "web"
listen = ":6000"
target = "127.0.0.1:8080"

[services.plugin]
# Accept HTTP on the public side and connect to an HTTP origin.
type = "http2http"
host_header_rewrite = "app.example.net"
# Re-evaluate the target for each request on a persistent connection.
target_per_request = true

[services.plugin.request_headers]
X-Forwarded-By = "rfrpc"
```

| `services.plugin.type` | Visitor → client | Client → origin | Certificate files on client |
|---|---|---|---|
| `http2http` | HTTP | HTTP | None |
| `http2https` | HTTP | HTTPS | Optional `ca_file` |
| `https2http` | HTTPS | HTTP | `cert_file` + `key_file` |
| `https2https` | HTTPS | HTTPS | `cert_file` + `key_file`, optional `ca_file` |

The `2` in plugin names means “to”. For HTTPS visitors, the client terminates TLS. Use a certificate covering the name visitors use. For HTTPS origins, use a `target` hostname covered by the origin certificate.

| Field under `[services.plugin]` | Default | Effect |
|---|---|---|
| `cert_file`, `key_file` | Required for HTTPS ingress | PEM visitor certificate chain and matching private key. Omit both for HTTP ingress. |
| `enable_http2` | `true` for HTTPS ingress | Allow HTTP/2 via ALPN. Omit for HTTP ingress. |
| `backend_http2` | `false` | Use HTTP/2 to the origin. Enable only for an HTTP/2-capable origin. |
| `ca_file` | System roots | Custom PEM trust roots for HTTPS origins. Omit for HTTP origins. |
| `host_header_rewrite` | Empty | Override Host, e.g. `"app.example.net"`. This does not change the dial address. |
| `request_headers` | Empty map | String pairs. Set Host with the previous field. Framing and connection headers such as Content-Length and Upgrade are rejected. |
| `target_per_request` | `false` | Requires `local_reload = true`. After a target change, new requests on existing HTTP connections use the new origin. In-flight requests finish on the old one. |

### Static files

```toml
[[services]]
name = "docs"
port = 6000

[services.plugin]
type = "static_file"
# Create public/index.html beside the client configuration.
root = "public"
strip_prefix = "docs"
list_directory = false
# Set both credentials together if the site needs HTTP Basic authentication.
# user = "reader"
# password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
```

`services.plugin.root` must be an existing directory. This maps `/docs/index.html` to `public/index.html`. `strip_prefix` defaults to empty and takes a relative URL prefix without a leading slash, trailing slash, `.` or `..` segments. `list_directory` defaults to `false`. `user` and `password` default to empty. Configure both together, with no colon in the username. Never put keys under `root`.

### HTTP and SOCKS5 forward proxies

```toml
[[services]]
name = "restricted"
listen = ":6000"

[services.plugin]
# Change to "socks5" for a SOCKS5 TCP proxy. Omit services.target.
type = "http_proxy"
user = "operator"
password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
allow_targets = ["127.0.0.1:8080", "[::1]:8080"]
max_connections = 16
```

Replace the example password before startup. Keep these proxies on a trusted network. The visitor’s connection to the gateway can expose credentials. Tunnel encryption covers only the rfrpc–rfrps link.

| Field under `[services.plugin]` | Default | Effect |
|---|---|---|
| `type` | Required | `"http_proxy"` or `"socks5"`. Both require credentials. |
| `user`, `password` | Required | Nonempty. HTTP usernames cannot contain `:`. SOCKS5 limits each to 1–255 bytes. |
| `allow_targets` | Required | Nonempty array of explicit IP and port pairs. DNS answers are filtered against the list. No wildcards or port zero. |
| `max_connections` | `64` | 1–65535 simultaneous connections. |
| `ca_file` | System roots | `http_proxy` only. Applies to absolute HTTPS URLs. CONNECT tunnels pass the TLS connection through. |

## Transport

| Both files | Default | Allowed values |
|---|---|---|
| `transport.protocol` | `"tcp"` | Native 0.1.1 accepts only TCP. |
| `transport.encryption` | `"required"` | TLS 1.3. `"off"` requires explicit SCRAM credentials on both sides and no `[tls]` or `[auth]`. |
| `transport.pool_count` | Gateway `4`, client `1` | Integer 0–16. The lower value bounds idle work connections per client. Zero uses on-demand connections only. |
| `transport.compression` | `"auto"` | `"auto"`, `"on"` or `"off"`. Applies to new work connections. |

### Compression

The row is the effective client policy after the service override. The column is the gateway policy. “Marked” means `compressible = true`. Zstandard can still skip blocks smaller than 1 KiB, blocks that do not shrink or work when the compressor is busy.

| Client / gateway | `auto` | `on` | `off` |
|---|---|---|---|
| `auto` | Marked only | Marked only, otherwise reject | Off |
| `on` | On | On | Reject |
| `off` | Off | Reject | Off |

## Connection Key and TLS

Choose one authentication scheme for **both** endpoints. Do not combine `[auth]` with device grants. Changing authentication mode requires a restart.

| Scheme | Gateway | Client |
|---|---|---|
| Shared Connection Key | `[auth]` | `client_id` + `[auth]` |
| Shared key + explicit certificate | `[auth]` + `[tls]` in file mode | `client_id` + `[auth]` + `[tls]` in file mode |
| Mutual TLS | `[tls]` + `[[grants]]` | `[tls]` |
| Plaintext SCRAM | `encryption = "off"` + `[[grants]]` | `encryption = "off"` + `[scram]` |

| Field | Required or default | Example and meaning |
|---|---|---|
| `auth.method` | Required in `[auth]` | `"token"` is the only native value. |
| `auth.token_file` | Choose this or `token` | `"connection.key"`. A regular file with one key, optionally followed by LF or CRLF. No symlink. |
| `auth.token` | Alternative to `token_file` | Inline Connection Key. Use the value generated by the gateway. Protect the entire configuration file. |
| `auth.allow_ports` | Gateway only, `["1024-65535"]` | Up to 1024 strings, e.g. `["6000", "6010-6015"]`. Inclusive, 1–65535. `[]` denies all. Control and active dashboard ports are reserved. The port must also be free. |
| `tls.mode` | Omit for mTLS | Set `"file"` on both sides only for token mode with a custom gateway certificate. Omit the entire `[tls]` table for automatic token TLS. |
| `tls.cert_file` | PEM | Local certificate chain. Required on both sides for mTLS, gateway only for token file mode. |
| `tls.key_file` | PEM | Private key matching `cert_file`. Keep each key on its own host. |
| `tls.ca_file` | PEM | mTLS uses it to verify the other peer. In token file mode, client only. Choose this or `use_system_ca = true`. |
| `tls.use_system_ca` | `false` | Use system roots on the token file-mode client. Omit `ca_file` in that case. |

A Connection Key encodes 32 random bytes as 43 unpadded Base64URL characters. Token mode uses SCRAM-SHA-256-PLUS bound to TLS 1.3 for control and work connections. Every holder shares the same trust and port policy. Rotate the key by replacing it on both sides and restarting them.

**Unix file access.** These rules apply to the file containing the key. With `auth.token`, that is the configuration itself. With `auth.token_file`, it is the referenced file. Generated configurations remain private (`0600`). Version 0.1.0 requires owner-only access. Starting with v0.1.1, the following rules apply when the process can read the file.

| Example modes | Startup behavior in v0.1.1 |
|---|---|
| `0600`, `0400` | Recommended for private credentials. |
| `0640`, `0440` | Accepted silently. Grant access only to a trusted group. |
| `0644`, `0444` | The CLI warns once at startup because other users may be able to read the key. |
| `0660`, `0666`, `0777` | Rejected because group or other users can modify the key. |

Automatic discovery also checks the file and working directory owner. Use `-c` for an explicitly trusted host-managed file. The service user needs read access to the file and search permission on each directory in the container path. See [Docker permissions](docker.md#mounted-files).

Automatic TLS creates a 90-day certificate and key in gateway memory, checks hourly and rotates at 30 days remaining. A restart creates a new certificate. The client stores no certificate or fingerprint. The Connection Key survives this rotation.

### Your own gateway certificate

Keep `[auth]`. Append this to `rfrps.toml`.

```toml
[tls]
mode = "file"
cert_file = "gateway.crt"
key_file = "gateway.key"
```

Set `server_name = "gateway.example.net"` at the top of `rfrpc.toml` if the address differs from the certificate name. Add the following block. Replace `ca_file` with `use_system_ca = true` for a public CA. Restart after replacing these files.

```toml
[tls]
mode = "file"
ca_file = "issuer.pem"
```

## Device grants

For separate device permissions, use [mTLS gateway](examples/mtls/rfrps.toml) and [mTLS client](examples/mtls/rfrpc.toml) instead of the token examples. The following lab uses a new private directory and a certificate for `edge.test`. In production use the actual gateway name.

```sh
umask 077
# On the offline issuer
rfrps id init --server-name edge.test --out issuer
# On the client
rfrpc id req --name studio --out device
# On the issuer, replace CSR_DIGEST with the independently verified DER SHA-256.
rfrps id issue --ca issuer --csr device/agent.csr --csr-sha256 CSR_DIGEST --name studio --ports 6000 --out issued
```

1. Transfer only `agent.csr` to the issuer. Confirm the 64 hexadecimal digits printed by `id req` through a separate trusted channel. Keep `ca-key.pem` offline and `agent-key.pem` on the device.
2. Put `issuer/gateway.pem`, `issuer/gateway-key.pem` and `issuer/ca.pem` beside the gateway TOML. Append the **entire** `issued/grant.toml` to that TOML once. No grant means no device admission.
3. Put `issued/agent.pem` and `issued/ca.pem` beside the device private key and client TOML. Run `rfrpc id check -c rfrpc.toml --grant issued/grant.toml` with the correct grant path. Verify both files before starting.

| Field in `[[grants]]` | Rule |
|---|---|
| `name` | Unique, 1–128 bytes without control characters. The identity CLI generates names of 1–63 ASCII letters, digits, dots, hyphens or underscores starting with a letter or digit. |
| `ports` | Required nonempty array of integers, e.g. `[6000, 6001]`. Values 1–65535. |
| `fingerprint` | mTLS device leaf SHA-256, 64 hexadecimal digits, unique across grants. Use the generated grant. |
| `previous_fingerprint` | Previous device leaf SHA-256 for renewal delivery. |
| `previous_der` | Encoded previous certificate supplied by the issuer. |
| `renewal_der` | Encoded replacement certificate. Use all three renewal fields together with the new fingerprint, or omit all three. |
| `verifier_file` | Plaintext SCRAM only. Set this instead of `fingerprint`. |

Run `rfrps id renew-device --help` on the issuer. When renewal is due, replace the old grant with the generated `renewal.toml` and reload grants. Keep the device name and ports unchanged during handover. The client must already have `auto_renew_device = true`. After installation and reconnection, deploy the new `grant.toml` to end delivery.

### Plaintext SCRAM

**This leaves application traffic unencrypted.** Use only on an independently protected network. Generate credentials with `rfrps id scram --name studio --ports 6000 --out credentials`. On both peers remove `[auth]` and `[tls]` and set `encryption = "off"` under `[transport]`. Append `grant.toml` to the gateway file and place `verifier.json` next to it. On the client omit `client_id` and `server_name` and add the following table.

```toml
[scram]
# Match the gateway grant. Transfer only the generated password to the client.
username = "studio"
password_file = "password.txt"
```

`scram.username` has the same syntax as `client_id`. `scram.password_file` contains 32–512 printable non-space ASCII bytes, optionally followed by line endings. Keep it private. Each credential file is limited to 4096 bytes. The generated verifier JSON contains `salt` (12–64 bytes), `iterations` (4096–262144), `stored_key` and `server_key` (32 bytes each). Binary fields are Base64-encoded.

## Dashboard and credentials

Automatic setup creates a loopback dashboard at [127.0.0.1:7500](http://127.0.0.1:7500/) with an `admin` password and salted hash. `rfrps --no-web` skips it on first use. A hand-written gateway file with no `[web]` has no dashboard. For a local dashboard add this table to the gateway file and **replace the password**.

```toml
[web]
enabled = true
listen = "127.0.0.1:7500"
user = "admin"
password = "REPLACE_WITH_A_UNIQUE_ADMIN_PASSWORD"
session_minutes = 720

# Optional read-only account. Use a different username and password.
[web.viewer]
user = "auditor"
password = "REPLACE_WITH_A_DIFFERENT_PASSWORD"
```

| Field | Default | Meaning |
|---|---|---|
| `web.enabled` | `true` within a table | Set `false` to disable the listener. |
| `web.listen` | Required in table | IP and nonzero port, even when disabled. Outside loopback, HTTPS and administrator credentials are required. |
| `web.user` | Empty | Administrator username without a colon. Token mode requires a username and password or hash. |
| `web.password` | Empty | Plaintext administrator password. Protect the file. Mutually exclusive with `password_hash`. |
| `web.password_hash` | Unset | Argon2id v19 with salt, memory 19456–65536 KiB, iterations 2–6 and parallelism 1–4. Incompatible with `web.viewer`. |
| `web.viewer.user`, `web.viewer.password` | No viewer | Both required together. Use a different name and password from the administrator. Requires `web.user` and `web.password`. |
| `web.session_minutes` | `720` | 1–10080 minutes from sign-in. Refresh does not extend the session. Restart signs everyone out. |
| `web.cert_file`, `web.key_file` | Unset | Set both PEM paths for dashboard HTTPS. Separate from the tunnel certificate. |

Open `/` or `/console/`. The Connection Key is separate from the dashboard password. Remembering a username stores only the name. Eight bad sign-in attempts from a source within a minute can block further attempts for a minute. Keep the original Host, scheme and Origin when using a reverse proxy.

For an automatically generated TOML with `password_hash`, run `rfrps admin reset -c rfrps.toml` and restart the gateway. Non-interactive startup and reset write credentials to `.rfrps-bootstrap` and `.rfrps-admin-reset` respectively. Collect them privately and remove the temporary copies. For `web.password`, edit the protected configuration and restart.

## Logs

Omit `[log]` for the normal process output. Add it on either side for structured events. To follow a connection across both hosts, correlate `run_id` and `flow_id`. Restart after logging changes.

```toml
[log]
# This path is relative to the working directory. Use "console" in containers.
to = "logs/gateway.jsonl"
level = "info"
format = "json"
max_days = 7
```

| Field | Default | Meaning |
|---|---|---|
| `log.to` | `"console"` | Console or writable file path. Use different files for the two programs. |
| `log.level` | `"info"` | `trace`, `debug`, `info`, `warn`, `error` |
| `log.format` | `"json"` | `"json"` for one object per line or `"text"` for key-value output. |
| `log.max_days` | `3` | Days to keep daily archives. `0` selects 3 days. Negative disables expiration. |

## Reload

Enable the relevant client flags **at startup**. Edit the original file, verify it, preview, then apply with the returned ID. Run local commands as the same OS user. If a preview becomes stale, review it again.

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload -c rfrpc.toml --dry-run -j
# Replace PREVIEW_ID with the ID returned by this client.
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
rfrpc status -c rfrpc.toml
```

| Change | How to apply |
|---|---|
| Client target only | `local_reload`. Existing streams normally finish on the original target. |
| Service list, ports or compression | Add `dynamic_services`. Removing a service closes its active connections. Release an old port before assigning it to a different service. |
| Client standby count or plugin | Add `dynamic_pool` or `dynamic_plugins` respectively. Plugin policy changes can close active streams. |
| Gateway grants | `rfrps reload grants --dry-run -j`. Removing a device or changing credentials disconnects that device. |
| Gateway pool limit or compression | `rfrps reload pool --dry-run -j` or `rfrps reload comp --dry-run -j`. Change one policy at a time. |
| mTLS files | `rfrps reload tls --dry-run -j`. Removing a trusted device CA or using `--reconnect` disconnects all devices. |
| Other startup settings | Restart the affected program. This includes the server address, shared key, token port policy, web credentials and permission flags. |

On the gateway replace `--dry-run` with `--if-preview ID` using `data.previewId`. Confirm the result with `rfrps info -j` and `rfrps proxies`. A timeout can occur after a change takes effect. Check the running state before retrying or restoring a saved file.

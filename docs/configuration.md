# Native configuration for rfrp

[Overview](../README.md) · [简体中文](configuration_zh.md) · [Installation and CLI](usage.md) · [Docker](docker.md) · [frp mode](frp.md)

Edit **`rfrps.toml`** on the gateway and **`rfrpc.toml`** on the host running your application. New to rfrp? [Run the local example](#run-the-sample-pair). To connect to an official frp endpoint, use the [frp configuration guide](frp.md).

**Check your version first.** This page covers v0.3.0. If you installed the [v0.2.0 release](https://github.com/HuChengSheng/rfrp/releases/tag/v0.2.0), use the [v0.2.0 configuration reference](https://github.com/HuChengSheng/rfrp/blob/v0.2.0/docs/configuration.md). Use matching gateway and client versions in native mode. Back up your configuration before [upgrading or rolling back](usage.md#upgrade-and-rollback).

| Goal | Settings |
|---|---|
| Connect a client | [Two hosts](#run-the-example-on-two-hosts) · [Gateway listener](#gateway) · [Client address](#client) · [Connection Key and TLS](#connection-key-and-tls) |
| Manage client access | [Tunnel accounts](#tunnel-accounts) · [Token and mTLS](#mixed-token-and-mtls-example) · [OIDC](#native-oidc-and-credential-helpers) · [Device grants](#device-grants) |
| Publish or access a service | [Services](#services) · [UDP](#udp-forwarding) · [Private services](#private-tcp-and-udp) · [Virtual network](#virtual-network) · [SSH](#ssh-reverse-forwarding) |
| Route by hostname or path | [HTTP and HTTPS](#shared-http-and-https-ports) · [TCPMUX](#shared-tcp-over-connect) · [Built-in backends](#built-in-backends) |
| Distribute or limit traffic | [Load balancing and health checks](#load-balancing-and-health-checks) · [Bandwidth limits](#bandwidth-limits) |
| Configure the tunnel | [Transport](#transport) · [Spare connections](#work-connections) · [Multiplexing](#tcp-multiplexing) · [Outbound proxies](#outbound-proxies) · [QUIC](#quic) · [Compression](#compression) |
| Update and save settings | [Fragments and environment variables](#configuration-fragments-and-environment-variables) · [Persistent mappings](#persistent-mappings) · [Reload or restart](#reload) |
| Monitor and troubleshoot | [Dashboard](#dashboard-and-credentials) · [Prometheus](#prometheus-metrics) · [Logs](#logs) · [Troubleshooting](usage.md#troubleshooting) |

## Run the sample pair

For automatic setup see [Quick start](../README.md#quick-start). To try TCP and UDP together, run the [self-contained local demo](examples/README.md#run-a-local-demo). The manual TCP example below binds to loopback. It assumes `rfrps` and `rfrpc` are on your `PATH` in each terminal.

If you built from source, copy [rfrps.toml](examples/rfrps.toml) and [rfrpc.toml](examples/rfrpc.toml) into a new private directory and change into it. If you installed v0.3.0, run these commands to get the matching examples.

```sh
mkdir -m 700 rfrp-local && cd rfrp-local
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.0/docs/examples
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"
```

Create the key once and validate both files in that directory.

```sh
# Exclusive creation protects an existing key.
umask 077
python3 -c "import secrets; open('connection.key', 'x').write(secrets.token_urlsafe(32))"
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

Use separate terminals in that directory. If you already have a service on port 8080, skip the first terminal. Otherwise the forwarded HTTP response should be `Hello through rfrp`. Serve only the `public` subdirectory so the key stays private.

```sh
# Terminal 1. Skip if you already have an app on 8080.
mkdir public
printf 'Hello through rfrp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
# Terminal 2
rfrps -c rfrps.toml
# Terminal 3
rfrpc -c rfrpc.toml
# Terminal 4
rfrps proxies -p 6000
curl -fsS http://127.0.0.1:6000/
```

### Run the example on two hosts

Suppose the gateway is at `192.168.1.3` and the application listens on TCP 8080 on the same host as `rfrpc`. Securely place the same `connection.key` next to each configuration file. Edit the following settings in the examples.

| File | Section | Example | Purpose |
|---|---|---|---|
| `rfrps.toml` | Top level | `listen = "0.0.0.0:7443"` | Accept client connections from other hosts. |
| `rfrps.toml` | Top level | `proxy_bind = "192.168.1.3"` | Publish the service on this local gateway address. |
| `rfrps.toml` | `[auth]` | `allow_ports = ["6000"]` | Allow the client to request only gateway port 6000. |
| `rfrpc.toml` | Top level | `server = "192.168.1.3:7443"` | Gateway address the client can reach. |
| `rfrpc.toml` | `[[services]]` | `listen = ":6000"` | Gateway port visitors connect to. Use either this setting or `port = 6000`. |
| `rfrpc.toml` | `[[services]]` | `target = "127.0.0.1:8080"` | Application address. If the app runs elsewhere, use an address reachable from the client. |

Replace the example IP. On the gateway firewall, allow the client to reach TCP 7443 and authorized visitors to reach TCP 6000. Start the gateway, then the client. Run `curl http://192.168.1.3:6000/` from a visitor host. The Connection Key authenticates the tunnel client. Protect visitor access in the application.

## File selection

Use `-c FILE` or `--config FILE` to select a configuration. Without a path, each program looks for a `.toml`, `.yaml`, `.yml` or `.json` file with its own name in the working directory. Specify a path if more than one matches. Use a private directory owned by the service user or root.

| Task | Gateway | Client |
|---|---|---|
| Check configuration | `rfrps verify -c rfrps.toml` | `rfrpc verify -c rfrpc.toml` |
| Start | `rfrps -c rfrps.toml` | `rfrpc -c rfrpc.toml` |
| Check status | `rfrps status` | `rfrpc st -c rfrpc.toml` |

- First use without a file creates `rfrps.toml` on the gateway. On the client, run `rfrpc -s HOST -m 6000:8080` to create `rfrpc.toml` after registration. Save and shortcut overrides use TOML. Native input is UTF-8, up to 4 MiB. Unknown fields are rejected.
- Place root keys before the first table header. A dotted field such as `auth.method` means `method` under `[auth]`. Each `[[services]]` starts a new mapping. Relative credential, certificate and static directory paths start at the configuration directory. Relative log paths start at the process working directory.

| Both files | Default | Meaning |
|---|---|---|
| `schema_version` | `1` | Integer. The only supported native schema version. |
| `mode` | `"native"` | Use `"frp"` only with a [launch file](frp.md) containing `[compat]`. Use `--mode frp` for a raw frp file. |
| `includes` | `[]` | Ordered list of fragment filenames. Place it before the first table. |

## Configuration fragments and environment variables

List files in `includes` at the top of the main file. Put frequently edited mappings and routes in those files. Keep authentication, transport, gateway listeners and reload options in the main file. Avoid name and port conflicts across files. Restrict write access to fragments because they can grant device access.

| Role | Lists allowed in fragments |
|---|---|
| `rfrpc` | `services`, `access` |
| `rfrps` | `routes`, `private_services`, `port_limits`, `grants` |

Each fragment needs at least one entry. You can mix TOML, JSON and YAML. Use at most 64 fragments and 4 MiB total including the root. Use explicit filenames relative to the main configuration directory. Parent traversal, duplicate files and recursive includes are rejected. Wildcards are not expanded. Relative credential, certificate and static directory paths still start at the **main configuration directory**.

```toml
# client.toml
includes = ["rules/site.toml"]
server = "127.0.0.1:7443"
client_id = "studio"
local_reload = true

[auth]
method = "token"
token_env = "RFRP_KEY"
```

```toml
# rules/site.toml
[[services]]
name = "site"
type = "http"
port = 18080
target = { env = "RFRP_BACKEND" }
```

Copy the [split example](examples/split/) with its `rules/` directory. The [gateway](examples/split/gateway.toml) loads the [HTTP route](examples/split/rules/http.toml) and the [client](examples/split/client.toml) loads the [site](examples/split/rules/site.toml). Start an HTTP backend on local port 8080, then run this local demo in **one shell** so both processes inherit the same temporary key.

```sh
export RFRP_KEY="$(openssl rand -base64 32)"
export RFRP_BACKEND=127.0.0.1:8080
rfrps verify -c gateway.toml
rfrpc verify -c client.toml
rfrps -c gateway.toml &
gateway_pid=$!
rfrpc -c client.toml &
client_pid=$!
# Wait for registration, then check the route and the selected service.
curl -fsS --retry 6 --retry-connrefused --retry-delay 1 -H 'Host: site.example.test' http://127.0.0.1:18080/
rfrpc -c client.toml st -n site
# Stop only this demo before trying the next one.
kill "$client_pid" "$gateway_pid"
wait "$client_pid" "$gateway_pid"
unset RFRP_KEY RFRP_BACKEND
```

`{ env = "NAME" }` reads a complete scalar value. Strings containing `${NAME}` stay literal. Variable names may contain ASCII letters, digits and underscores, up to 128 bytes, and cannot start with a digit. Values must be nonempty UTF-8 without control characters, up to 4096 bytes. Use decimal digits for port numbers. Missing variables or invalid types fail validation.

| Scope | Fields supporting environment references |
|---|---|
| Gateway root | `listen`, `proxy_bind` |
| Gateway `routes` / `port_limits` | Route `port`, `host`, `client` and `service`, rate limit `port` |
| Client root | `server`, `client_id` |
| Client `transport` | `dns_server` |
| Client `services` | `name`, `port` (including its `listen` alias), `target` |
| Gateway `private_services` and client `access` | `provider`, `service` |

Use `auth.token_env` or `auth.token_file` for the Connection Key. Ordinary fields may appear in status output or logs, so never reference secrets there. Restart after changing the shell or container environment. Keep secret values out of the repository.

After editing a fragment, verify and [reload](#reload) the main file. Preview client changes with `rfrpc reload -c client.toml --dry-run`. On the gateway, use `rfrps reload grants --dry-run` for device grants or `rfrps reload routes --dry-run` for shared routes. Failed validation leaves the current configuration active.

| Error location | Where to look |
|---|---|
| `includes[0] at line 11, column 6 [services[1].port]` | Open the first fragment at line 11, column 6. Check `port` on the second service. |
| `Store services[0].port` | Use `rfrpc store ls` to check whether the first saved mapping conflicts with a port in the files. |
| Missing field or invalid port range | Check the indicated table and the original `count` setting. |

When [backing up the configuration](usage.md#offline-backup-on-linux), keep the main file, fragments and credentials together with their relative paths intact. Recreate any external files and environment variables on the new host.

## Gateway

[rfrps.toml](examples/rfrps.toml) · [Device example](examples/mtls/rfrps.toml)

| Root key | Default | Example and effect |
|---|---|---|
| `listen` | `"0.0.0.0:7443"` | Address clients connect to. Use a local gateway IP and port, for example `"[::]:7443"`. Allow TCP by default or UDP for QUIC. |
| `direct_ports` | Unset | For direct PTCP or VNET connections, specify two distinct UDP ports on the gateway, for example `[7444, 7445]`. |
| `proxy_bind` | `"0.0.0.0"` | IP only. `"127.0.0.1"` restricts every mapping to a local caller such as a reverse proxy. |
| `gateway_ca_file` | Unset | Issuer CA bundle for the gateway's own leaf. Set it when client and gateway certificates use different CAs. |
| `auto_reload_tls` | `false` | Watch gateway certificate files. Supply `gateway_ca_file` or `tls.ca_file` for verification. A replacement must expire later and keep the same names, trust roots and issuers. |
| `disconnect_on_device_expiry` | `false` | mTLS only. `true` closes active sessions at device certificate expiry. New handshakes always check validity. |
| `accept_backend_reports` | `false` | Allow private TCP and UDP destination reports with mutual TLS device grants. Enable only when needed. |
| `grants` | `[]` | Standalone mTLS or plaintext SCRAM grants. Omit when using `[auth]`. |
| `routes` | `[]` | Shared TCP, HTTP, HTTPS or TCPMUX listeners. Each `[[routes]]` maps a destination to a service. |
| `port_limits` | `[]` | Bidirectional caps for gateway ports, one rule per port. |
| `private_services` | `[]` | Authorize device access per provider, service and protocol. See [reload gateway private rules](#reload-gateway-private-rules). |
| `ssh` | Off | Separate public-key login for OpenSSH reverse TCP forwarding. |
| `metrics` | Off | [Prometheus metrics](#prometheus-metrics) on an independent loopback listener. |

## SSH reverse forwarding

The gateway supports standard OpenSSH reverse TCP forwarding without installing `rfrpc`. Omit `[ssh]` to leave the SSH listener off. The SSH connection uses SSH encryption and its own public keys. Native `rfrpc` sessions keep their existing TLS and authentication settings. Shell access, command execution, SFTP, local forwarding and password login are disabled.

### Loopback example

Copy [gateway.toml](examples/ssh/gateway.toml) into a new private directory. Have a test application listening on `127.0.0.1:8080`. Generate disposable keys for this local test and start the gateway.

```sh
umask 077
set -C
openssl rand -base64 32 > connection.key
ssh-keygen -t ed25519 -N '' -f gateway_ssh_key
ssh-keygen -t ed25519 -N '' -f studio
rfrps verify -c gateway.toml
rfrps -c gateway.toml
```

In another terminal, use the same directory. Pin the gateway's public key and leave this command running.

```sh
printf '[127.0.0.1]:2222 %s\n' "$(cat gateway_ssh_key.pub)" > known_hosts
ssh -NT -i ./studio -p 2222 -o IdentitiesOnly=yes \
  -o UserKnownHostsFile=./known_hosts -o StrictHostKeyChecking=yes \
  -o ExitOnForwardFailure=yes -R 6000:127.0.0.1:8080 studio@127.0.0.1
```

Connect to `127.0.0.1:6000` on the gateway. For an HTTP application try `curl http://127.0.0.1:6000/`. The SSH client connects to port 8080 on its own host. Repeat `-R` for multiple TCP forwards. Use `-R 0:127.0.0.1:8080` to request the first available authorized port. The SSH client reports the allocated number. Closing the SSH connection releases its listeners and streams. Canceling just one mapping stops new connections while existing streams can finish.

### Shared routes and private access over SSH

A single SSH connection can serve multiple backends. In `[ssh.users.services]`, the gateway assigns each service a number for `-R`. Rules in `[[routes]]` and `[[private_services]]` control access. **The service number opens no extra port.** With `site = 10080` and `-R 10080:127.0.0.1:8080`, visitors connect to port 18080 on the gateway. The gateway selects `site` by host name and the SSH client connects to its local port 8080.

Stop the previous demo and keep the keys and `known_hosts`. Copy [routes.toml](examples/ssh/routes.toml) and [access.toml](examples/ssh/access.toml) into the same directory. Create a separate account token for the authorized private client `laptop` and start the gateway.

```sh
umask 077
set -C
openssl rand -base64 32 > laptop.key
rfrps verify -c routes.toml
rfrpc verify -c access.toml
rfrps -c routes.toml
```

In a second terminal, use the same directory. Keep the `-R` options for the services you have running on the SSH client.

```sh
ssh -NT -i ./studio -p 2222 -o IdentitiesOnly=yes \
  -o UserKnownHostsFile=./known_hosts -o StrictHostKeyChecking=yes \
  -o ExitOnForwardFailure=yes \
  -R 10080:127.0.0.1:8080 -R 10443:127.0.0.1:8443 \
  -R 10022:127.0.0.1:22 -R 10600:127.0.0.1:9000 studio@127.0.0.1
```

| Ingress | Gateway match | Target on SSH client |
|---|---|---|
| HTTP | Port 18080, Host `site.example.test` | 8080 |
| HTTPS passthrough | Port 18443, SNI `secure.example.test` | 8443, backend provides the certificate |
| TCPMUX | Port 18081, `CONNECT shell.example.test:22` | 22 |
| Private TCP | Only `laptop` can reach service `private` on `ssh:studio`. No public application port. | 9000 |

Test the public route with `curl -fsS -H 'Host: site.example.test' http://127.0.0.1:18080/`. For private access, keep `-R 10600:127.0.0.1:9000`, run an application on TCP 9000 on the SSH client and start `rfrpc -c access.toml` on the laptop. If the application speaks HTTP, try `curl -fsS http://127.0.0.1:16000/` from the laptop. On separate hosts, update the addresses and deliver `laptop.key` only to the gateway and the laptop. The SSH provider needs only its own private key and the verified gateway public host key.

**SSH providers support relay only.** On the access client, use `path = "relay"` or leave the default `"auto"`. Seeing `ssh_relay_only` in `rfrpc info` is expected. The `"direct"` setting requires [direct private TCP](#optional-direct-private-tcp) with `rfrpc` on the provider. Use application encryption for end-to-end privacy.

### SSH settings

| Field | Meaning |
|---|---|
| `ssh.listen` | Required IP and TCP port for SSH logins, separate from the application ports and other gateway listeners. |
| `ssh.host_key_file` | Persistent, unencrypted OpenSSH host private key. Restrict file access to the gateway account. Relative paths start at the configuration directory. |
| `ssh.users[].name` | Unique SSH login name, 1–64 ASCII letters, digits, dots, hyphens or underscores. Configure 1–256 `[[ssh.users]]` entries. |
| `ssh.users[].public_key_file` | One distinct plain OpenSSH public key per user. Comments do not assign identity. Key options, duplicate keys and reusing the host key are rejected. |
| `ssh.users[].bind` | Gateway address for dedicated TCP ports. Defaults to `127.0.0.1`. Use a loopback address or the exact `proxy_bind` IP. The client request must match. |
| `ssh.users[].ports` | Optional dedicated TCP ports. Reserved even when offline, independent of `auth.allow_ports`. `-R 0` selects only from this list. Gateway `[[port_limits]]` apply to the actual listener port. |
| `ssh.users[].services` | Optional table mapping service names to `-R` numbers from 1 to 65535. Each user needs 1–64 distinct ports and numbers combined. Use the default loopback bind for named requests. Shared listeners use `proxy_bind`. Each named service can serve only one protocol and listener port. |

For separate hosts, generate each private key on its owner. Transfer only the client public key to the gateway and the verified gateway public key to the client. Set `ssh.listen` to a reachable gateway address and replace the SSH destination and known-hosts entry accordingly. To publish a service on all IPv4 interfaces, explicitly set both `proxy_bind` and the user's `bind` to `"0.0.0.0"` and request `-R 0.0.0.0:6000:127.0.0.1:8080`. Limit visitor access with the host firewall. SSH protects only the SSH segment. The gateway controls the listening address and port. The SSH client selects the destination service.

Restart `rfrps` after changing SSH settings or key files. Use `rfrps ssh` to compare the running host fingerprint with `ssh-keygen -lf gateway_ssh_key.pub`. Check `rfrps ts -T ssh`, `rfrps proxy -u studio`, `rfrps conn -p 6000` and `rfrps ev -T ssh`. The console supports transport and user filters. Key fingerprints stay in local management. For `v0@` commands and key restrictions, see the [SSH gateway in frp mode](frp-examples.md#ssh-gateway).

## Client

[rfrpc.toml](examples/rfrpc.toml) · [Device example](examples/mtls/rfrpc.toml)

| Root key | Default | Example and effect |
|---|---|---|
| `server` | Required | Gateway `host:port`, e.g. `"edge.example.net:7443"` or `"[::1]:7443"`. Only the `-s` shortcut adds a missing port. |
| `client_id` | Generated | Identifies this client in the console and CLI. For a fixed ID, use 1–64 ASCII letters, digits, `.`, `_` or `-`. Quick setup saves the ID. Omitting it in a hand-written file generates a new ID on each start. Select a login account with `auth.name`. Omit `client_id` for standalone device grants. |
| `server_name` | Host from `server` | If the gateway address differs from the name on your certificate, enter the certificate name. Omit for automatic certificates or plaintext. |
| `local_status` | `true` | Allow same-user local status and info queries and [client drain and stop commands](usage.md#drain-and-stop-a-client). |
| `local_reload` | `false` | Requires `local_status`. Permit local target changes. Quick setup enables it when saving a new file. |
| `dynamic_services` | `false` | Requires `local_reload`. Add, remove, move or change compression of services and update PTCP/PUDP access listeners. Quick setup enables it for new saved files. |
| `store_file` | Unset | Enable [persistent mappings](#persistent-mappings). Requires `dynamic_services`. Relative to the main file. |
| `dynamic_backends` | `false` | Requires `local_reload`. Change backend type, credentials or settings. Add `dynamic_services` for new services. The alias `dynamic_plugins` is also accepted. Use one spelling. |
| `dynamic_pool` | `false` | Requires `local_reload`. Change the client's requested standby count on reload. |
| `dynamic_pool_limit` | `false` | Accept live changes to the gateway pool cap. All clients still accepting work must opt in. |
| `dynamic_ports` | `false` | Suspend unauthorized mappings and reactivate them when access is restored. By default, an unauthorized fixed port rejects the batch. Use `services.port = 0` for automatic assignment. |
| `reload_ca_on_reconnect` | `false` | mTLS only. Re-read the CA file before a new login. A failed read causes a retry. |
| `auto_renew_device` | `false` | Standalone or named mTLS only. Trust the enrollment CA via `tls.ca_file` and allow writing to the certificate directory. Installing a verified replacement triggers a reconnect. |
| `services` | `[]` | Up to 64 mappings per session. An empty list opens no application ports. |
| `access` | `[]` | Loopback listeners for PTCP and PUDP, or links to authorized virtual peers. |
| `vnet.address` | Unset | Local virtual IP and prefix. Required for VNET only. |

Each client can have up to 64 services and 64 access entries across the main file, fragments and Store. If `rfrpc verify -c rfrpc.toml` reports that the registration exceeds 64 KiB, shorten service or provider names on both ends or distribute mappings across clients. Splitting the same entries into files does not reduce registration size.

## Persistent mappings

Set these root fields in `rfrpc.toml` before the first table. In the [sample client](examples/rfrpc.toml), `local_reload` and `dynamic_services` are already enabled. Uncomment `store_file` without duplicating the other keys. Restart the client after enabling the Store or changing its path.

```toml
local_reload = true
dynamic_services = true
# Relative to the main configuration file. The directory must already exist.
store_file = "routes.store"
```

With `/etc/rfrp/rfrpc.toml`, the client saves mappings in `/etc/rfrp/routes.store`. [Mount the directory read-write](docker.md#persist-dynamic-mappings). Use a separate Store per client. With `--config-dir`, keep the Store and its lock outside the scanned directory.

Run these commands as the same user on the client host. Start with an empty Store and allow port 6001 on the gateway. Omit `-c` to discover the configuration in the current directory.

```sh
rfrpc help store
rfrpc store ls -j
rfrpc store add demo 6001:8080 --dry-run
rfrpc store add demo 6001:8080 --if-revision 0
rfrpc store get demo -j
rfrpc store set demo 6001:8081 --if-revision 1
rfrpc st demo
rfrpc store rm demo --if-revision 2
rfrpc store add dns 6001:192.168.1.50:53/udp
```

- `add` requires a new name. `set` replaces a complete saved entry. `rm` deletes it. Existing streams keep the original target after a target-only change. Moving a port or removing a mapping closes related streams. Remove a service before switching its protocol. Use `0:8080` for automatic port assignment. The assigned port can change on restart.
- The persistent `revision` in `ls -j` starts at 0 and increments after each change. The optional `--if-revision` rejects stale writes. `--dry-run` checks locally. Applying checks gateway access, socket availability and write permissions. Use `rfrpc info -j` for `store_revision`, `store_entries` and each mapping's `source`.
- Store entries cannot replace mappings from the main file or fragments. If you also edited the files, run `rfrpc reload` first. Manage entries with `rfrpc store` and back up the Store file separately. After an external edit, review the file and restart the client to resume writes.
- The first save creates the Store. Give the service account read and write access to its directory. A read-only directory allows existing valid mappings to load but prevents changes. An unreadable or corrupt file stops startup. If the client reconnects after a failed save, check `rfrpc store ls` and `rfrpc st` before retrying.

Use `-f` with one definition. For example, save the following as `web.toml` and run `rfrpc store add -f web.toml`. Configure the gateway route with the matching domain, client, service and port first.

```toml
kind = "service"
name = "docs"
type = "http"
port = 8088
target = "http://127.0.0.1:8080"
```

`kind = "service"` supports TCP, UDP, HTTP, HTTPS, TCPMUX, PTCP and PUDP. Use `host:port` or, for HTTP and gateway-terminated HTTPS, `http://host:port`. Omit `compression` to inherit the [client default](#compression). Omit `port` for private services. PTCP providers can enable `direct = true`. Keep certificates, built-in backends, VNET and authentication in the main configuration. The following private access entry requires [device identities and gateway permission](#private-tcp-and-udp).

```toml
kind = "access"
name = "office-web"
type = "ptcp"
provider = "studio"
service = "web"
bind = "127.0.0.1:16000"
# PTCP supports auto, direct and relay. Omit path for PUDP.
path = "auto"
```

## Services

Repeat `[[services]]` in `rfrpc.toml`. The following table shows two **alternative** port spellings. Use one per service.

| Field | Default | Meaning |
|---|---|---|
| `services.name` | Required | Unique within the session, 1–128 UTF-8 bytes, no control characters. Use it in `rfrpc status web`. |
| `services.type` | `"tcp"` | `"tcp"` and `"udp"` use dedicated ports by default. `"http"`, `"tcpmux"` and `"https"` use shared gateway routes. `"ptcp"`, `"pudp"` and `"vnet"` are for authorized devices only. |
| `services.listen` | Public services only, unless `port` is set | `":6000"` requests gateway port 6000. IP comes from `proxy_bind`. |
| `services.port` | Alias of `listen` | Request an authorized port in 1–65535 or use `0` for a dedicated TCP or UDP listener. TCP and UDP may share a number. Omit both fields for private services. |
| `services.count` | Unset | [Consecutive port mappings](#consecutive-port-mappings) for dedicated TCP or UDP. Up to 64 mappings per session after expansion. |
| `services.target` | Omit for VNET, static files and forward proxies | Use `host:port`, `http://host:port`, `https://host:port` or `unix:/path`. Bracket IPv6 addresses. Omit credentials, paths and queries in HTTP URLs. UDP takes only `host:port`. |
| `services.cert_file`, `services.key_file` | None | Supply the PEM certificate chain and private key together to terminate visitor TLS on the client. |
| `services.ca_file` | System roots | Custom PEM trust roots for `https://` origins only. |
| `services.compression` | Inherit | `"auto"`, `"on"` or `"off"`. An explicit value overrides the client default. |
| `services.multiplex` | Inherits `transport.multiplex` | Set `true` to multiplex this service or `false` for dedicated connections. Omit on v0.2.0. See [TCP multiplexing](#tcp-multiplexing). |
| `services.bandwidth_limit` | Unlimited | Combined rate for all connections to the service, e.g. `"2 MiB/s"`. |
| `services.proxy_protocol` | Off | Send [PROXY headers](#forwarding-source-addresses) to a compatible backend. |
| `services.report_backend` | `false` | Direct TCP or UDP targets with mutual TLS device grants. Requires `accept_backend_reports` on the gateway. May disclose the private target address. |
| `services.direct` | `false` | Allow direct [PTCP](#optional-direct-private-tcp) or [VNET](#virtual-network) paths. The gateway rule must also allow them. |
| `services.peer` | VNET only | Required peer IP without a subnet prefix. The remote client must use this address. |
| `services.http`, `services.files`, `services.forward` | None | Optional HTTP settings, static files or a forward proxy. Choose one. The original `[services.plugin]` form can still be used separately. |

### Consecutive port mappings

```toml
[[services]]
name = "worker"
type = "tcp"
port = 6000
target = "127.0.0.1:8000"
# Pair gateway ports 6000–6002 with backend ports 8000–8002.
count = 3
```

Authorize ports 6000–6002 on the gateway. The example creates these mappings.

| Mapping name | Gateway port | Target on the client |
|---|---|---|
| `worker-6000` | `6000` | `127.0.0.1:8000` |
| `worker-6001` | `6001` | `127.0.0.1:8001` |
| `worker-6002` | `6002` | `127.0.0.1:8002` |

- Use `count` with TCP or UDP. Specify a fixed nonzero gateway port and a `host:port` target. Neither range may end above 65535.
- Even `count = 1` adds a port suffix. Omit `count` to keep the original name. Names including the suffix must fit in 128 bytes.
- Bandwidth limits apply per mapping. To change the count online, enable `local_reload` and `dynamic_services` at startup.

### Automatic port assignment

For a token gateway, restrict `allow_ports` in the existing `[auth]` table of `rfrps.toml`, for example `allow_ports = ["6000-6010"]`. Apply the change with `rfrps reload users`. For standalone mTLS grants and SCRAM the gateway selects from the device grant. In Docker, publish the same range for each required protocol, e.g. `-p 6000-6010:6000-6010/tcp -p 6000-6010:6000-6010/udp`. Check host firewall rules separately.

```toml
# Append to rfrpc.toml. Only the public port is assigned at registration.
[[services]]
name = "preview"
port = 0
target = "127.0.0.1:8080"

[[services]]
name = "discovery"
type = "udp"
listen = ":0" # Equivalent to port = 0. Do not set both.
target = "127.0.0.1:5353"
```

Read the actual ports in `rfrpc st`, `rfrps proxies` or the dashboard's mappings list. For an automatic service, `rfrpc info -j` distinguishes `requested_port` (0) from `port` (assigned number, or null while offline). TCP and UDP are assigned independently. Use fixed ports for a stable public address or for a shared gateway route.

Fixed ports take priority. Automatic allocation skips control, management and shared ports. If any assignment fails, the whole registration fails. A failed reload leaves existing mappings active. Previews do not reserve ports.

Run `rfrpc st` after reconnecting to check the assigned port. Choose a fixed port if the address must stay the same. With `dynamic_ports = true`, revoking port access disconnects affected clients from that service and suspends the mapping. Restoring access allows it to resume.

### UDP forwarding

Set `type = "udp"` for a UDP service. Keep TCP 7443 open for the default tunnel or UDP 7443 for [QUIC](#quic). Also allow UDP 6000 for the example below. Packets may be empty or carry up to 65,507 bytes. Each mapping supports up to 128 associations, subject to the client's 128 concurrent transfers. An association expires after 30 seconds of inactivity.

On gateways with multiple IPs, builds after v0.3.0 use the local unicast IP that received a UDP request to send the reply. Keep the wildcard `proxy_bind` to accept traffic on all addresses of the selected family. A caller using the same source IP and port to reach two gateway IPs uses two associations, each counting toward `max_sources`.

If rfrps warns that UDP packet information is unavailable, or you run v0.3.0, set `proxy_bind` to one local IP for mappings and `listen` to a specific address and port for PTCP and VNET discovery. This limits which addresses accept traffic. In Docker, use addresses available inside the container. If address translation maps several public IPs to one container IP, the gateway sees only that container IP.

```toml
# Add to rfrpc.toml. Allow port 6000 on the gateway and publish 6000/udp in Docker.
[[services]]
name = "udp-demo"
type = "udp"
port = 6000
target = "192.168.1.50:5000"
```

#### Limit UDP queues

Configure public UDP in `rfrps.toml` and private PUDP on the access client in `rfrpc.toml`. These settings apply to requests arriving at the local listener. Each side configures its own limits. Restart the affected process after changes.

```toml
# Per UDP association. These two values are the defaults.
[transport.udp]
source_packets = 16
source_bytes = 131072

# Optional ceilings for each mapping. Adjust to the application.
[transport.udp.mapping]
max_sources = 32
max_queued_packets = 256
max_queued_bytes = 1048576

# Optional shared budget for all UDP listeners on one client session.
[transport.udp.session]
max_sources = 96
max_queued_packets = 512
max_queued_bytes = 4194304
```

| Field | Default | Purpose and range |
|---|---|---|
| `source_packets` | `16` | Packets waiting for forwarding per source, 1–1,024. |
| `source_bytes` | `131072` | Bytes waiting per source, 1–16,777,216. |
| `max_sources` | Unset | Simultaneous sources, 1–128. |
| `max_queued_packets` | Unset | Total packets waiting across sources, 1–131,072. |
| `max_queued_bytes` | Unset | Total bytes waiting across sources, 1–1,073,741,824. |

Set the three `max_` options under `[transport.udp.mapping]` for each mapping or `[transport.udp.session]` for the whole client. Omit them to apply no extra limits. New packets drop when any limit is reached. An empty packet counts as one packet. Run `rfrps udp -j` to check `udp.dropped_packets`, then inspect `udp.mapping`, `udp.session` and `udp.drops` to identify the limit.

#### Inspect per-source UDP destinations

Enable reporting only with mTLS device grants and only when the gateway may see private addresses. Both settings default to `false`.

1. Set `accept_backend_reports = true` at the top of `rfrps.toml`.
2. Set `report_backend = true` in the matching `[[services]]` entry in `rfrpc.toml`.
3. Run `rfrps conn -t udp -b` for each source's destination or `rfrps proxy -t udp -b` for the latest report per mapping.

`connected` confirms that a destination was selected. It cannot confirm delivery. After a reload, new sources use the new target and existing sources keep the previous one.

## Private TCP and UDP

Use private TCP (`ptcp`) or private UDP (`pudp`) to give selected devices access without opening a public service port. Run `rfrpc` on the provider and on the access host. Point the visitor's application at the local `bind` address. For an OpenSSH-only provider, see [private access over SSH](#shared-routes-and-private-access-over-ssh).

Each client uses TLS 1.3 to the relay by default. Use HTTPS or SSH in the application if the gateway must not see the content.

| Role | Example | Settings |
|---|---|---|
| Gateway | [gateway.toml](examples/private/gateway.toml) | Each `[[private_services]]` rule specifies `provider`, `service`, `type` and an explicit `allow` list of account or device grant names. `allow_ports = []` disables public port grants. |
| Provider studio | [provider.toml](examples/private/provider.toml) | Set `type = "ptcp"` or `"pudp"` under `[[services]]` with `name` and `target`. Omit `port` and `listen`. |
| Access client laptop | [access.toml](examples/private/access.toml) | Match `provider`, `service` and `type` in `[[access]]`. Use a loopback address for `bind`. TCP and UDP may share a port number. |

For a local test, copy the three TOML files to a new private directory and generate two distinct keys. On separate hosts, change the gateway `listen` and both `server` addresses. Give the gateway both keys and each client only its own key over a trusted channel. Keep keys outside website directories. In Docker, loopback belongs to the container’s network namespace.

```sh
# Work in a new private directory containing the three sample TOML files.
umask 077
set -C
openssl rand -base64 32 > studio.key
openssl rand -base64 32 > laptop.key

rfrps verify -c gateway.toml
rfrpc verify -c provider.toml
rfrpc verify -c access.toml
```

```sh
# Start each process in a separate terminal.
rfrps -c gateway.toml
rfrpc -c provider.toml
rfrpc -c access.toml

# An existing HTTP app on the provider's 127.0.0.1:8080 is enough for this check.
curl -fsS http://127.0.0.1:16000/
rfrpc st -c access.toml -t ptcp
rfrps proxies -t pudp
# Shows active flows only. A short HTTP request may have finished already.
rfrps conn -t ptcp -j
```

TCP and UDP can use port 8080 simultaneously. To test PUDP, run the first block on the provider and the second on the access client. Skip the first block if you already have a UDP echo service on port 8080.

```sh
# Provider. Start this one-shot UDP echo service next to the HTTP app.
python3 - <<'PY'
import socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    sock.settimeout(60)
    sock.bind(("127.0.0.1", 8080))
    data, peer = sock.recvfrom(65535)
    sock.sendto(data, peer)
PY
```

```sh
# Access client. Run within 60 seconds and check the returned bytes.
python3 - <<'PY'
import socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    sock.settimeout(5)
    sock.connect(("127.0.0.1", 16000))
    sock.send(b"rfrp UDP")
    if sock.recv(65535) != b"rfrp UDP":
        raise SystemExit("Unexpected UDP response")
    print("UDP round trip OK")
PY
```

Each UDP source gets its own association with a 30-second idle timeout. Empty datagrams and payloads up to 65,507 bytes are supported. PTCP preserves TCP half-close.

For relayed traffic, each client can choose its own [compression](#compression) setting. Direct PTCP uses the access client's setting. PUDP always uses the relay.

- Use named accounts for private services. `provider` and `allow` refer to authenticated accounts. Devices sharing an account share its privileges, including private access. Standalone mutual TLS uses grant names, and SSH providers use `ssh:NAME`.
- Pass `--private-only` instead of `--ports` to `rfrps id issue` to issue a device with no public ports. For explicitly unencrypted tunnels use `rfrps id scram --private-only`. Private service rules are still required.
- Service names must be unique per provider. Each rule allows up to 64 distinct device names without wildcards. The gateway accepts up to 1,024 rules. Each client can have up to 64 access listeners. `listening` indicates a local listener. The gateway checks each request and the provider may be offline.
- [Manage tunnel accounts](#tunnel-accounts) online. Restart the client to change VNET interface settings. Providers can add or remove services with `dynamic_services`. Keep application authentication enabled because other local processes can use the loopback listener.

### Reload gateway private rules

Edit only `[[private_services]]` in the original gateway configuration or its fragments. To pause all access to `web` in the [gateway example](examples/private/gateway.toml), change its `allow = ["laptop"]` to `allow = []`. The UDP permissions for `echo` stay active. Run the following as the gateway's OS user. Gateway rule updates work independently of the client's `dynamic_services` setting.

```sh
rfrps verify -c gateway.toml
rfrps reload priv --dry-run -j
# Replace PREVIEW_ID with data.previewId from this gateway.
rfrps reload private --if-preview PREVIEW_ID
rfrps info -j
rfrps conn -t ptcp
```

- Use `priv` as a shortcut for `private`. Review changes with `--dry-run`. If `changesTruncated` is true, check the full file. The preview lists up to 64 changes.
- `affectedConnections` estimates the number of affected connections, including requests waiting for a provider reply. The actual count may change.
- Apply reviewed changes with `--if-preview`. If the preview expired or you changed other settings, correct the file and preview again. After a timeout, check `data.config.privateRevision` and `privateRules` in `rfrps info -j`. Revocations may already be effective.
- Removing a visitor ends that device's relayed, direct and UDP connections to the service. Deleting a rule denies all access and new provider registrations for that service. An online provider can remain registered. Restoring the rule allows connected devices to open new flows again. On reconnect the gateway checks every requested access target.
- For PTCP and PUDP, `allow = []` pauses access while allowing provider registration. Keep a matching rule for a named SSH service. VNET requires exactly one peer per rule. Remove the rule to pause the link. Restart the client for virtual interface changes.
- Disabling `direct` closes direct links and cancels direct negotiations. Established relays keep working. New requests follow the client's `path` policy. Configure `direct_ports` at startup. The observation sockets remain bound after disabling the last direct rule. Remove `direct_ports` and restart the gateway to close them.

### Reload private access listeners

Enable `local_reload = true` and `dynamic_services = true` at the top of the access client configuration before starting `rfrpc`. While the client is online, edit `[[access]]` in the main file or a fragment. For example, change the `web` listener's `bind` to `"127.0.0.1:16001"` and keep `echo` on UDP port 16000.

```sh
rfrpc verify -c access.toml
rfrpc reload -c access.toml --dry-run -j
# Use the preview_id from the previous command.
rfrpc reload -c access.toml --if-preview PREVIEW_ID
rfrpc info -c access.toml -j
```

- Preview checks the local configuration. `access_changes.removed` and `access_changes.added` show the affected listeners. Replacements appear in both lists. Preview again if the configuration changes.
- On apply, the gateway checks the authenticated device against the provider, service and protocol. The local bind address stays on the client. An occupied port, denied access or rejected public mapping in the same update leaves existing listeners and connections in place.
- Removing an entry or changing its port, service or `path` closes its connections and UDP associations. Other listeners stay active. Reordering entries or spelling out the default policy preserves connections.
- Check `target_revision` and `access` in `rfrpc info`. Reconnects use the last applied configuration in memory. A process restart rereads the files, so fix or revert rejected edits before restarting.

### Optional direct private TCP

The gateway authorizes every connection. Private TCP (`ptcp`) defaults to `path = "auto"`. Private UDP (`pudp`) only supports relay. Set `path` on the access client under the matching `[[access]]` entry.

| PTCP policy | Order for a new connection | If neither direct path works |
|---|---|---|
| `auto` (default) | LAN first when eligible, then the external UDP mapping | Relay through the gateway |
| `direct` | LAN first when eligible, then the external UDP mapping | Close the request without relay |
| `relay` | Gateway only | Skip all direct probes |

To enable direct access to the `web` service, keep the existing accounts and permissions and edit these settings.

| File | Where | Setting |
|---|---|---|
| [gateway.toml](examples/private/gateway.toml) | Before the first table | `direct_ports = [7444, 7445]` |
| Same gateway file | Matching `[[private_services]]` entry | `direct = true` |
| [provider.toml](examples/private/provider.toml) | Matching `[[services]]` entry | `direct = true` |
| [access.toml](examples/private/access.toml) | Matching `[[access]]` entry | Keep `path = "auto"` or choose a mode above. |

Restart the gateway and provider. Allow two distinct UDP ports from 1024 to 65535 on the gateway. Avoid control and dashboard ports. In Docker, publish the same port numbers inside and outside the container, for example `-p 7444:7444/udp -p 7445:7445/udp`. No separate STUN service is required.

Direct connections require TLS 1.3. When using an outbound proxy or disabling TLS, leave direct access off on the provider and choose `"relay"` or `"auto"` on the access client. Set `transport.source_ip` to restrict the local address. Choose `"relay"` to avoid sharing local or public addresses with the peer.

After a failed direct attempt, `auto` uses the relay for that entry for five seconds. If an established connection breaks, your application must reconnect.

**Upgrade note**  Use the same version on the gateway, provider and access client. Choosing `relay` skips discovery but cannot make incompatible native protocols interoperate.

On the access client, run `rfrpc info -c access.toml -j` and inspect `access[].routing`. `last_path` shows `lan` (local network), `direct` (public address), `relay` or `refused`. The gateway counts only relayed traffic. Check the provider for direct traffic.

| `last_failure` | What to check |
|---|---|
| `disabled` | Enable `direct` on both the gateway rule and the provider service. |
| `mapping_changed`, `discovery` | Check both UDP ports and match the internal and external port numbers. Use `auto` or `relay` if direct connections are unreliable. |
| `address_family` | Check whether both clients can use the same IP version to reach the gateway. |
| `handshake` | Check that the peer's network and firewall allow UDP. |
| `cooldown` | Wait five seconds and try a new request. |

## Virtual network

Use `type = "vnet"` for a bidirectional IP link between two authorized clients. The gateway does not expose a public application port. Unlike a port mapping, this gives a peer IP connectivity to services listening on the virtual interface, including wildcard listeners. Apply host firewall rules and keep application authentication enabled. Use PTCP or PUDP if the peer only needs a single service.

Linux clients need a TUN device and network administration privileges. In Docker, start the client with `--device /dev/net/tun --cap-add NET_ADMIN` and make sure the service account can use both. The gateway needs neither. macOS is unverified. Other client platforms are unsupported.

1. Create `studio.key` and `laptop.key` as in [Private TCP and UDP](#private-tcp-and-udp). Give the gateway both keys and each client only its own key.
2. Copy the three example files below to their respective machines, next to the required keys. Replace `gateway.example.net` in **both** client files. Choose a subnet that does not overlap the gateway, a local interface or an existing route.
3. Run `rfrps verify -c gateway.toml` and `rfrpc verify -c provider.toml` / `rfrpc verify -c access.toml` on the corresponding machines. Verification does not create an interface. Start each process with the same arguments minus `verify`.
4. Check `rfrpc info -c access.toml -j` for `vnet.online_peers` and `vnet.peer_errors`. If ICMP is allowed, try `ping -c 3 10.223.189.1` from the laptop and `ping -c 3 10.223.189.2` from the studio. Otherwise connect to a service bound to the peer's virtual address. Use `rfrps conn -t vnet` to inspect ownership at the gateway.

| File | Settings |
|---|---|
| [gateway.toml](examples/vnet/gateway.toml) | Each `[[private_services]]` entry names one `provider`, one `service` and exactly one other identity in `allow`. Use a separate named entry per pair. |
| [provider.toml](examples/vnet/provider.toml) | `[vnet] address = "10.223.189.1/24"` sets the local IP and subnet. Under `[[services]]` set `peer = "10.223.189.2"`. Omit `target`, `port` and `listen`. |
| [access.toml](examples/vnet/access.toml) | Set the local address to `10.223.189.2/24`. Under `[[access]]` match the provider and service and set `peer = "10.223.189.1"`. Omit `bind`. This client maintains the link and reconnects after a disconnect. |

Each client uses one virtual interface with MTU 1420. Pick one private IPv4 subnet or one IPv6 unique-local subnet, for example `fd62:624::1/64` and `fd62:624::2/64`. Enter peer addresses without a prefix and use each peer only once. TLS 1.3 is required. The access client defaults to `auto`. The examples use relay until you enable direct connections on the gateway and provider as described in [PTCP direct setup](#optional-direct-private-tcp). Set `path = "direct"` to forbid relay or `path = "relay"` to skip direct probes. Only packets between the exact configured local and peer addresses can cross a link. The clients do not route traffic for other hosts.

Upgrade both clients to use separate streams for TCP and UDP on a direct VNET link. This can reduce delays for small UDP packets during large downloads. No extra port or setting is needed. If one client only supports a single stream, the link automatically uses that mode. Relay connections keep their existing behavior.

The local `vnet` status reports sent and received IP bytes, dropped packets and online peers for the current session. A peer address mismatch leaves the link offline. Check both files before restarting. Address and peer changes require a client restart. Stopping a client or losing its gateway session removes the interface and connected route.

## Shared HTTP and HTTPS ports

The example forwards HTTP requests to port 8080 on the private host. **The tunnel between `rfrps` and `rfrpc` uses TLS 1.3 by default.** The visitor and backend connections in this example use plaintext HTTP. To protect those connections, choose HTTPS as shown below.

```toml
# Append to rfrps.toml. Allow TCP 6000 in the gateway policy.
[[routes]]
type = "http"
host = "app.example.test"
port = 6000
client = "studio"
service = "web"
# Optional. Enable only if the origin returns 2xx for this path.
# health_path = "/ready"
# replicas = [{ client = "studio-2", service = "web" }]
```

```toml
# Replace the example [[services]] in rfrpc.toml. Keep client_id = "studio".
[[services]]
name = "web"
type = "http"
port = 6000
target = "http://127.0.0.1:8080"
```

```sh
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
# Start both peers, then make an HTTP request without changing DNS.
curl --resolve app.example.test:6000:127.0.0.1 http://app.example.test:6000/
rfrps proxies --domain app.example.test -j
```

### Choosing where HTTPS terminates

The two `type` values describe the **visitor**. The scheme in `target` controls the **origin**. Tunnel certificates, dashboard certificates and visitor certificates serve separate purposes. The automatic tunnel certificate cannot secure a public website.

| Visitor | Gateway `[[routes]]` | Client `[[services]]` |
|---|---|---|
| HTTP | `type = "http"` | `type = "http"`, `target = "http://127.0.0.1:8080"` |
| HTTPS, gateway decrypts | `type = "https"`, `cert_file` and `key_file` | `type = "https"`, `target = "http://127.0.0.1:8080"` |
| HTTPS, origin decrypts | `type = "https"`, omit both files | `type = "https"`, bare `target = "127.0.0.1:8443"` pointing to a TLS listener |
| HTTPS, client decrypts | `type = "https"`, omit both files | `type = "https"`, `cert_file` and `key_file`, `target = "http://127.0.0.1:8080"` |

After termination, change the target to `https://origin.example.net:8443` for a new, verified TLS connection from rfrpc to the origin. The hostname must match its certificate. The client uses system trust roots or the PEM roots in `services.ca_file`. A bare address passes the received bytes through. To route by path on HTTPS, place the certificate and key on the gateway.

### Gateway route fields

| Field under `[[routes]]` | Meaning |
|---|---|
| `type`, `port` | Required. Choose HTTP, HTTPS passthrough or HTTPS termination per TCP port. Each port binds on `proxy_bind` and must be authorized. In Docker publish it separately from the tunnel port. |
| `host` | Required DNS name. Exact names take precedence over `*.example.test`, which matches one label. Gateway TLS termination requires exact names, matching SNI and Host, and the same certificate files across all paths of one host. |
| `path` | Defaults to `"/"`. Longest matching segment prefix wins. `/api` matches `/api/users` and excludes `/apix`. The requested path is forwarded unchanged. Passthrough supports only `"/"`. |
| `user` or `client`, `service` | For a named account use `user = "office"`. Use `client` for an instance with global access, a standalone grant or an SSH identity. Choose one selector per destination, including each replica. Match the service name, type and port. |
| `cert_file`, `key_file` | Omit both for SNI passthrough. Set both to PEM files to accept HTTP/1.1 and HTTP/2 over HTTPS at the gateway. |
| `basic_auth` | Optional `{ user = "viewer", password = "REPLACE_ME" }` on gateway-terminated HTTPS only. The gateway removes the credentials before forwarding. |
| `replicas` | Extra client/service pairs with optional weights, up to 32 members including the first. |
| `health_path` | HTTP GET through the tunnel. Only 2xx succeeds. See [health checks](#load-balancing-and-health-checks) for intervals, timeouts and thresholds. Unavailable for passthrough. |

For HTTP and HTTPS terminated at the gateway, rfrps sets `X-Forwarded-For`, `X-Forwarded-Host` and `X-Forwarded-Proto`. For a 404, check the host and path. For a 503, check the selected route's backend status in the dashboard. The gateway does not retry a shorter path. The 60-second limit for response headers includes upload time.

The gateway supports up to 64 shared ports, 1,024 rules and 2,048 total memberships. Client service additions and removals can use `dynamic_services`. Restart the client to change where it terminates visitor TLS.

### Reload shared routes online

Edit `[[routes]]` in the original file or its fragments. Run `rfrps reload routes` as the gateway's OS user. The aliases are `route` and `rt`. To try this with the HTTP example above, keep the original `app.example.test` rule and add a second hostname for the same service.

```toml
# Append this rule to the gateway configuration.
[[routes]]
type = "http"
port = 6000
host = "api.example.test"
client = "studio"
service = "web"
```

```sh
# Verify the edited file and review the proposed changes.
rfrps verify -c rfrps.toml
rfrps reload rt --dry-run -j

# Replace PREVIEW_ID with data.previewId from the same gateway.
rfrps reload routes --if-preview PREVIEW_ID
rfrps info -j
rfrps proxy --domain api.example.test -j
curl -H 'Host: api.example.test' http://127.0.0.1:6000/
```

**What changes**

- Keep the same listening ports, protocols and TLS termination modes. Change hostnames, paths, CONNECT destination ports, backends, weights, balancing, health checks or access credentials. Keep at least one rule on each existing port. Restart for listener changes, protocol or TLS mode changes, or SSH selector assignments.
- New HTTP requests use the updated rules, even on existing connections. In-flight requests, established TCP and CONNECT sessions, upgraded connections and HTTPS passthrough continue. Changing a password does not close existing connections.
- Check that the certificate covers each new HTTPS hostname. Keep existing certificate paths unchanged. After replacing the files, run `rfrps reload vhost`. Preview certificate changes again if you edit the site list.
- When replacing a backend, add the new member and check its health before removing the old one. Removing the last rule can leave a service registered without receiving traffic. Restore a matching rule before the client reconnects.

**Preview and rollback**

`--dry-run` lists up to 64 changes and hides credentials. Check the full file if `changesTruncated` is true. Invalid settings or expired previews leave the current rules in effect. Check `data.config.routesRevision` and `sharedRoutes` in `rfrps info -j`. To roll back, restore the original file, preview and apply again.

### Rotate site certificates online

The gateway supports online certificate replacement for gateway-terminated HTTPS and TLS-protected TCPMUX. Run the commands as the gateway's OS user. Keep a secure copy of the previous chain and key. Deploy the new PEM files at the active site’s `cert_file` and `key_file` paths before previewing the update.

```sh
# Check the current identities before replacing the files.
rfrps cert

# Deploy the complete PEM files at their original paths, then preview.
rfrps reload vhost --dry-run -j

# Use data.previewId from that preview.
rfrps reload vhost --if-preview PREVIEW_ID
rfrps info -j
rfrps cert -j
```

- `reload vhost` rereads the chain and key for every configured site. Route files stay unchanged. Rotation is explicit. For one-step validation and application, run `rfrps reload vhost`. A renewal hook can run this command once all files are in place.
- Put the site certificate first, followed by the intermediate certificates in order. Check the expiry date, private key and hostname. All paths on the same host and port share a certificate. Visitors must trust its issuer.
- Secure TCPMUX uses one proxy certificate per port. The `host` field names the CONNECT destination. The replacement must retain all DNS and IP subject alternative names (SANs) from the proxy certificate loaded at startup. Additional names are allowed.
- If any check fails, the entire active set stays in place. After application, new handshakes use the new set. Existing HTTP/1.1, HTTP/2 and CONNECT connections continue. HTTPS passthrough, client-side termination, dashboard TLS and tunnel TLS are independent. Use `rfrps reload tls` for the tunnel identity.
- `rfrps cert -j` lists the port, host, validity and SHA-256 digests of the leaf and chain under `data.sites`. Monitoring shows the earliest site expiry. Check `data.config.vhostTlsRevision` and `data.last_vhost_reload` in `rfrps info -j` for the outcome. A chain-only change advances the revision. Identical chains leave it unchanged.
- Changing the candidate chain after preview invalidates the ID. To roll back, restore the previous valid files at their original paths, preview again and apply. Correct rejected files on disk before restarting the gateway.

## Shared TCP over CONNECT

Use a dedicated HTTP/1.1 CONNECT listener to share one port between fixed TCP destinations. Start with the sample pair, keeping the gateway on loopback. Use the following rules instead of the shared HTTP example.

```toml
# Append to rfrps.toml. The example binds only on loopback.
[[routes]]
type = "tcpmux"
port = 6000
# Only this CONNECT authority can select the service.
host = "app.example.test"
connect_port = 80
client = "studio"
service = "app"
# Optional HTTPS proxy. Use the same proxy certificate on this whole listener.
# cert_file = "proxy.crt"
# key_file = "proxy.key"
# basic_auth = { user = "viewer", password = "REPLACE_WITH_A_UNIQUE_PASSWORD" }
```

```toml
# Replace the sample client service. Keep client_id = "studio".
[[services]]
name = "app"
type = "tcpmux"
port = 6000
# Only rfrpc dials this private address.
target = "127.0.0.1:8080"
```

```sh
# Start both peers with a local HTTP server on port 8080.
curl --noproxy "" --proxy http://127.0.0.1:6000 --proxytunnel http://app.example.test/
rfrps proxies -t tcpmux -j
rfrps conn -t tcpmux
```

`port` is the gateway listener. `host` and `connect_port` select a route. The target can be a fixed `host:port` or `unix:/path`. The gateway never dials an address supplied by the visitor. To add another service, repeat both tables with a unique service name and a different destination host or port. `replicas` and one-label wildcards are supported. Exact hostnames take precedence for all ports. Omit `path` and `health_path`.

Keep the plain proxy on a trusted network. For a public listener, configure TLS with a certificate matching the **proxy** hostname, set `basic_auth` on each protected route and use an HTTPS proxy client. Proxy credentials require TLS. Only the tunneled bytes reach the service. The default gateway-to-client tunnel uses TLS 1.3 independently.

The CONNECT authority and HTTP Host must both specify the same host and nonzero port. The gateway responds with 200 only after the backend connects. Expect 407 for invalid credentials, 404 for an unknown destination, 503 when no member is available and 502 if the selected backend fails to connect.

## Load balancing and health checks

Define members under `[[routes]]` on the gateway. Clients keep `type = "tcp"`. Without a shared rule, a regular TCP service retains its dedicated listener. Use the example below instead of other examples on port 6000. Run one service on each client, with a different `client_id` at the top of each file. For independent permissions, configure separate named accounts and replace `client` with `user` on the primary and each replica.

```toml
# rfrps.toml. Append this rule to the sample gateway.
[[routes]]
type = "tcp"
port = 6000
client = "studio"
service = "web"
weight = 2
replicas = [{ client = "studio-2", service = "web", weight = 1 }]
# Optional override. The default for TCP is least_conn.
# balance = "round_robin"

# Optional. Enable only when the backend accepts short probe connections.
[routes.health]
interval_secs = 5
timeout_ms = 3000
failures = 2
successes = 1
```

```toml
# Replace the sample service in each rfrpc.toml.
# Set client_id at the TOP of each file to "studio" or "studio-2".
[[services]]
name = "web"
type = "tcp"
port = 6000
target = "127.0.0.1:8080"
```

| `balance` | Default for | When to choose it |
|---|---|---|
| `round_robin` | HTTP and HTTPS terminated at the gateway | Rotate requests by weight when they take similar amounts of time. |
| `least_conn` | TCP, HTTPS passthrough and TCPMUX | Favor less busy backends when connection durations vary. |
| `ip_hash` | Explicit selection only | Keep requests from one source IP on the same backend when possible. Shared NAT or an upstream proxy can concentrate traffic. |

`weight` defaults to `1` and accepts integers from 1 to 1000. With `round_robin` and the weights above, `studio` typically receives about twice as many requests as `studio-2`. A group can contain up to 32 members. If all are unavailable, HTTP returns 503 and TCP closes new connections.

**Configure health checks**

- For TCP, add `[routes.health]` to the route to test whether the client can connect to its TCP target or Unix socket. Omit it for built-in services without a dial target.
- For HTTP or HTTPS terminated at the gateway, set `health_path = "/ready"` in `[[routes]]`. Make sure a GET returns 2xx. With only the path configured, one failure takes the backend out of rotation. To change the thresholds, add the table below. Place `health_path` and `balance` before `[routes.health]`.

| Field in `[routes.health]` | Default | Description |
|---|---|---|
| `interval_secs` | `5` | Seconds from the end of one check to the start of the next, 1–3600. |
| `timeout_ms` | `3000` | Timeout per check in milliseconds, 100–10000. |
| `failures` | `2` | Consecutive failures before traffic stops, 1–100. |
| `successes` | `1` | Consecutive successes before a new or recovering backend receives traffic, 1–100. |

- Inspect `routes` in `rfrps proxies -p 6000 -j` or open mapping details in the dashboard for the effective policy, weight and health state. [Reload shared routes online](#reload-shared-routes-online) to update checks on existing listeners.

### Check route health from a client

The standard `rfrpc st` and `rfrpc info` commands read local state. Add `-H` or `--health` to request the gateway's latest routing decisions for this session. A query does not dial any backend or trigger an HTTP probe.

```sh
rfrpc st -H
rfrpc st web -H -c rfrpc.toml
rfrpc status -t http --health -j
```

`STATUS` describes registration. `HEALTH` reports the gateway's decision after applying the configured thresholds. A single service can match multiple hosts or paths. The four count columns summarize these rules. For example, `running / mixed` with `HEALTHY=1` and `UNHEALTHY=1` means the mapping remains registered and one of two rules passes its check. Inspect `rfrps proxies -j` on the gateway to identify the rule.

| HEALTH | Meaning |
|---|---|
| `healthy` / `unhealthy` | All associated rules pass or all fail their health checks. |
| `pending` | Waiting for the first consecutive success or failure threshold. |
| `mixed` | Rules have different states, including a mix of checked and unchecked rules. |
| `unchecked` | No check is configured, or the service uses a dedicated port, UDP or private forwarding. |
| `unrouted` | The shared mapping is registered and no gateway rule currently matches it. |
| `suspended` / `offline` | The port is suspended or the client has no online session. |
| `unavailable` | The query timed out, the peer lacks support or the session is changing. Retry later. |

With `-j` each provider service has a `route_health.state` field. Shared route results include `healthy`, `unhealthy`, `pending` and `unchecked` counts. Local private access listeners show their listener status only. Queries allow up to two seconds for a gateway response. Unavailable results do not reuse an earlier snapshot.

## Forwarding source addresses

HTTP and gateway-terminated HTTPS rebuild forwarding headers automatically. Set `proxy_protocol = "v2"` under a client `[[services]]` entry only when its backend expects PROXY headers. Omit it to send application bytes unchanged. Tunnel TLS is required. Restart the client to change this setting.

- TCP, Unix streams, TCPMUX, HTTPS SNI passthrough and raw TLS termination on a client TCP service accept `"v1"` or `"v2"`. The header is written once before application bytes. With SNI passthrough it precedes the TLS ClientHello.
- Native UDP accepts `"v2"` only and prefixes every datagram with the source and destination. Datagrams exceeding 65,507 bytes including the header are dropped whole. The destination is the local IP and port that received the request. On v0.3.0 or when packet information is unavailable, the header uses the bound listener address, which can be a wildcard.
- Private PTCP and PUDP identify a visiting device and do not add a public source header.

## Bandwidth limits

Each peer can enforce a limit independently. The sample values below are optional.

```toml
# rfrpc.toml. Replace the sample service.
[[services]]
name = "web"
type = "tcp"
port = 6000
target = "127.0.0.1:8080"
# One budget for all connections and both directions of this service.
bandwidth_limit = "2 MiB/s"
```

```toml
# Append to rfrps.toml. Does not open or grant the port.
[[port_limits]]
port = 6000
# All services on this port share the total, even across clients.
bandwidth_limit = "8 MiB/s"
```

- Use a positive integer in bytes per second, or a whole number with `B/s`, `KiB/s`, `MiB/s` or `GiB/s`. Omit the field for unlimited traffic. Zero, fractional values and unknown units are rejected.
- The gateway enforces one aggregate budget per numeric port across all clients, routes, TCP and UDP. The client enforces a separate budget per service. Both local limits apply. Each budget includes both directions and allows up to one second of burst credit.
- Limits apply to traffic before compression, including forwarded HTTP headers, health checks and passthrough TLS data. Tunnel encryption overhead and control traffic are excluded.
- Streams wait for credit. UDP packets that do not fit the available credit are dropped whole. An empty packet costs one byte. Keep the rate at least as high as the largest expected datagram in bytes.
- Inspect `rfrpc info -j` for `bandwidth_bytes_per_second` and UDP `rate_limited_packets`, `rfrps info -j` for `portLimitsBytesPerSecond` and `rfrps proxies -t udp -j` for gateway drops under `udp.rate_limited_packets`. Restart the affected peer to change an existing limit. Reloading a target does not reset the service budget.

## Built-in backends

Choose **one** example to replace the `[[services]]` block of the sample client. Keep the gateway bound to loopback for these examples. Each one uses the same gateway port.

### HTTP bridges

Use `[services.http]` in `rfrpc.toml` to rewrite headers, enable HTTP/2 or reuse connections to an HTTP backend.

| Goal | Configuration |
|---|---|
| Forward a shared HTTP route to local port 8080 | Set `target = "127.0.0.1:8080"` and omit `[services.http]`. |
| Reuse connections to an HTTP backend | Set `target = "http://127.0.0.1:8080"` and add `[services.http]`. Keep the empty table if you need no other options. |
| Send a specific hostname to the backend | Set `host_header_rewrite` in `[services.http]`. |
| Send new requests on persistent connections to a changed target | Set `local_reload = true` at the top of the file and `target_per_request = true` under `[services.http]`. |

To try this with the [split example](examples/split/client.toml), replace `rules/site.toml` with [`rules/bridge.toml`](examples/split/rules/bridge.toml) in `includes`. Leave the gateway unchanged.

If your application identifies users by TCP connection, use a dedicated TCP mapping or HTTPS passthrough. `multiplex = false` only controls tunnel sharing. It does not guarantee an exclusive backend connection.

```toml
[[services]]
name = "web"
listen = ":6000"
target = "http://127.0.0.1:8080"

[services.http]
# Optional HTTP settings for a dedicated port or a shared web route.
host_header_rewrite = "app.example.net"
# Requires local_reload = true at the top of rfrpc.toml.
target_per_request = true

[services.http.request_headers]
X-Forwarded-By = "rfrpc"
```

Use these options with an `http://` or `https://` target. Set `cert_file`, `key_file` and `ca_file` directly under `[[services]]` before `[services.http]`.

| Field under `[services.http]` | Default | Effect |
|---|---|---|
| `enable_http2` | `true` for client termination | Allow HTTP/2 via ALPN. Only for client termination. |
| `backend_http2` | `false` | Use HTTP/2 to the origin. Enable only for an HTTP/2-capable origin. |
| `host_header_rewrite` | Empty | Override Host, e.g. `"app.example.net"`. This does not change the dial address. |
| `request_headers` | Empty map | String pairs. Set Host with the previous field. Framing and connection headers such as Content-Length and Upgrade are rejected. |
| `target_per_request` | `false` | Requires `local_reload = true`. After a target change, new requests on existing HTTP connections use the new origin. In-flight requests finish on the old one. |

### Static files

```toml
[[services]]
name = "docs"
port = 6000

[services.files]
# Create public/index.html beside the client configuration.
root = "public"
strip_prefix = "docs"
list_directory = false
# Set both credentials together if the site needs HTTP Basic authentication.
# user = "reader"
# password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
```

This example serves `public/index.html` at `/docs/index.html`. Keep keys and configuration files outside the site directory.

| Field in `[services.files]` | Default | Usage |
|---|---|---|
| `root` | Required | Choose an existing site directory. Relative paths start at the main client configuration directory. |
| `strip_prefix` | Empty | URL prefix to remove, such as `"docs"`. Omit leading and trailing slashes and avoid `.` and `..` segments. |
| `list_directory` | `false` | Set `true` to allow directory listings. |
| `user`, `password` | Both empty | Supply both for HTTP Basic authentication. The username cannot contain a colon. |

### HTTP and SOCKS5 forward proxies

```toml
[[services]]
name = "restricted"
listen = ":6000"

[services.forward]
# Change to "socks5" for a SOCKS5 TCP proxy. Omit services.target.
protocol = "http"
user = "operator"
password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
allow_targets = ["127.0.0.1:8080", "[::1]:8080"]
max_connections = 16
```

Replace the example password before startup. Keep these proxies on a trusted network. The visitor’s connection to the gateway can expose credentials. Tunnel encryption covers only the rfrpc–rfrps link.

| Field under `[services.forward]` | Default | Effect |
|---|---|---|
| `protocol` | Required | `"http"` or `"socks5"`. Both require credentials. |
| `user`, `password` | Required | Nonempty. HTTP usernames cannot contain `:`. SOCKS5 limits each to 1–255 bytes. |
| `allow_targets` | Required | Nonempty array of explicit IP and port pairs. DNS answers are filtered against the list. No wildcards or port zero. |
| `max_connections` | `64` | 1–65535 simultaneous connections. |
| `ca_file` | System roots | `http` only. Applies to absolute HTTPS URLs. CONNECT tunnels pass the TLS connection through. |

### Unix sockets and TLS termination

Relative paths start at the client configuration directory. Grant the example ports on the gateway. Avoid exposing privileged interfaces such as the Docker control socket.

```toml
# A TCP visitor reaches a Unix socket on a Unix client.
[[services]]
name = "unix"
port = 6001
target = "unix:echo.sock"

# Terminate visitor TLS on the client before opening the raw TCP backend.
[[services]]
name = "secure"
port = 6002
target = "127.0.0.1:9000"
cert_file = "visitor.crt"
key_file = "visitor.key"
```

On Linux, use `target = "unix:@echo"` for an abstract socket. The backend must share the client's network namespace. Use `target = "unix:./@echo"` for a filesystem socket named `@echo`. Native TCP health checks use the same address resolution.

Run `rfrpc st secure -T` for separate success, failure and timeout counts for visitor TLS handshakes and backend TCP dials. Use `rfrpc st secure -T -j` for the `tls2raw` object. A failed or timed-out handshake never opens the backend. A target-only change keeps the registration's counters. Removing and re-adding the service or logging in again resets them.

## Transport

Set these fields under `[transport]`. For example, to set `transport.protocol`, write `protocol = "tcp"` inside that table. To forward UDP traffic, add a [UDP mapping](#udp-forwarding) without changing the tunnel protocol.

| Field | Default | Where and how to set it |
|---|---|---|
| `transport.protocol` | `"tcp"` | Set the same value on both ends. Choose `"tcp"`, `"websocket"` (`"ws"`), `"wss"` or [`"quic"`](#quic). Restart both programs after a change. |
| `transport.encryption` | `"required"` | Uses TLS 1.3 by default. Set `"off"` on both ends only for TCP with [plaintext SCRAM](#plaintext-scram). |
| `transport.websocket_path` | `"/rfrp"` | WS and WSS only. Use the same path on both ends. Start with `/` and use up to 512 ASCII letters, digits, slashes or `-._~`. Avoid consecutive slashes, `.` or `..` segments and query strings. |
| `transport.multiplex` | `false` on TCP, WS and WSS clients, `true` on TLS gateways | Set `true` on the client to enable [multiplexing](#tcp-multiplexing). Set `false` on the gateway to disallow it. QUIC and OIDC require multiplexing. |
| `transport.pool_count` | Gateway `4`, client `"auto"` | The gateway caps the number of spares per client. The client sets how many it wants. Both accept integers from 0 to 16. See [versions and examples](#work-connections). |
| `transport.compression` | `"auto"` | **Client only.** Choose `"auto"`, `"on"` or `"off"`. Each service can override the [compression setting](#compression). |

### Work connections

`transport.pool_count` keeps spare connections ready to reduce the wait for new requests. Most installations can omit it. Keeping spares does not open connections to your application.

| File | Accepted values | If omitted |
|---|---|---|
| `rfrps.toml` | Integer `0`–`16`, the maximum per client. | Limit of `4`. |
| `rfrpc.toml`, v0.3.0 | `"auto"` or an integer from `0` to `16`. | `"auto"` adjusts the number of spares as needed. Fully multiplexed services open streams on demand. |
| `rfrpc.toml`, v0.2.0 | Integer `0`–`16` only. | `1` for dedicated connections, `0` for multiplexing. |

Set `0` to disable prewarming. The gateway's limit takes precedence. For example, with the default gateway limit of `4`, add this to `rfrpc.toml` to keep two spares.

```toml
[transport]
pool_count = 2
```

Run `rfrps pool -d` on the gateway to see the limit, target and idle count. On the client, run `rfrpc info -c rfrpc.toml -j` to compare `pool_requested` with `pool_target`. v0.3.0 also shows `pool_mode` and the number of spares being opened in `pool_connecting`.

Automatic sizing needs no extra switches. To [reload](#reload) the client setting, enable `local_reload` and `dynamic_pool` at startup. To change the gateway limit online, enable `dynamic_pool_limit` on every client still accepting new requests.

### Codec capacity

Use `--codec-capacity` at startup to limit how many compression and decompression jobs can run at once. Leave it on `auto` for most deployments. This command-line flag applies to native mode in v0.3.0. Omit it on v0.2.0 and keep it out of TOML files.

| Value | Effect |
|---|---|
| Omitted or `auto` | Eight times the [worker count at startup](usage.md#worker-threads). The default on two CPUs is `16`. |
| Integer | Choose 2–16 times the startup worker count. A warning shows any adjustment to the nearest valid value. For example, `--workers 2` allows `4`–`32`. |

```sh
rfrps --codec-capacity auto -c rfrps.toml
rfrpc --workers 2 --codec-capacity 12 --config-dir ./clients
```

Clients started together with `--config-dir` share this limit. Restart to change it. Check `codec_capacity` in `rfrpc info -c rfrpc.toml -j` or `data.config.codecCapacity` in `rfrps info -j`.

### TCP multiplexing

Set `multiplex` in `[transport]` in `rfrpc.toml`. Try `true` for frequent short connections and `false` for long file transfers. Restart the client after changing the global setting.

```toml
[transport]
# Enable multiplexing for this client.
multiplex = true
```

Gateways allow multiplexing by default. If you set `multiplex = false` under `[transport]` in `rfrps.toml`, disable multiplexing on the client as well or registration will fail.

**Per-service settings (v0.3.0).** A `multiplex` value in `[[services]]` overrides the client default. This example multiplexes SSH and uses dedicated connections for files. On v0.2.0, set `multiplex` only under `[transport]`.

```toml
[transport]
# The default applies to services without their own override.
multiplex = true

[[services]]
name = "ssh"
port = 6022
target = "127.0.0.1:22"

[[services]]
name = "files"
port = 9000
target = "127.0.0.1:9000"
# Use a dedicated TLS connection for each file transfer.
multiplex = false
compression = "off"
```

QUIC and OIDC require multiplexing. Plaintext SCRAM requires dedicated connections. For private relays, each client controls its link to the gateway. Direct connections are unaffected.

- **Check the result.** Run `rfrps ts` to inspect `MUX` and `WORK`. `mixed` means both modes are in use. Check `default_multiplex` and each service's `multiplex` in `rfrpc info -j`. For routing by CONNECT target, see [shared TCP over CONNECT](#shared-tcp-over-connect).
- **Change one service.** Enable `local_reload` and `dynamic_services` at startup. Preview edits with `rfrpc reload --dry-run`. Reloading affects new connections only.
- **When to restart.** Restart the client when changing the global default, enabling multiplexing for the first time or changing the type of prewarmed connections. If the spare count also changes, enable `dynamic_pool` or set `pool_count = 0` in advance.

### WebSocket and WSS

Choose one transport per gateway listener. For direct access or a TCP load balancer passing TLS through to rfrps, set these options in the existing `[transport]` table of both files.

```toml
[transport]
# Use WSS when the proxy passes TLS through to rfrps.
protocol = "wss"
websocket_path = "/edge/tunnel"
multiplex = true
```

- **HTTP reverse proxy with path routing.** Set `protocol = "websocket"` on both ends. Use HTTP/1.1 and forward the original path and the `Upgrade` and `Connection` headers. The initial hostname and path are visible. Keep credentials out of the path.
- **Direct connection or TLS passthrough.** Set `protocol = "wss"` on both ends. Pass TLS through to `rfrps`. Terminating TLS at the proxy prevents the connection.

Both options support automatic certificates, custom gateway certificates and mutual TLS. If the certificate name differs from the host in `server`, set `server_name` at the top of the client file.

### Outbound proxies

Configure the proxy for reaching the gateway in **`rfrpc.toml`**. By default, the client connects directly and uses system DNS. Set `proxy_from_env = true` to read proxy settings from the environment.

| Client field | Default | Meaning |
|---|---|---|
| `transport.source_ip` | OS selection | Local unicast IP, without a port. Applies to TCP, WebSocket, WSS and QUIC. Use an address on the client itself. This also pins native direct paths to this source address. |
| `transport.dial_timeout_ms` | `10000` | Total timeout for connecting to the gateway, including DNS, proxies and authentication. Set 100–120000 milliseconds. |
| `transport.dns_server` | System DNS | Resolver IP for the first hop, with an optional port (default 53). Accepts `"192.168.1.1"`, `"[::1]:5353"` or `{ env = "RFRP_DNS" }`. |
| `transport.proxy_from_env` | `false` | Allow one proxy from the process environment. Explicit proxy tables take priority. |
| `transport.proxy` | Direct | One table or an ordered array of 1–4 tables. Supported for TCP, WebSocket and WSS. QUIC rejects this option. |
| `type` | Required | `"http"` or `"https"` for CONNECT, or `"socks5"`. |
| `address` | Required | `host:port` or `[IPv6]:port`. Omit URL schemes, credentials and paths. |
| `user`, `password_file` | None | Set both for HTTP Basic or SOCKS5 password authentication. Each value is 1–255 bytes without control characters. The password file contains one line. HTTP usernames cannot contain a colon. |
| `ca_file` | System roots | HTTPS proxy only. PEM CA bundle for the proxy, separate from gateway trust. File paths are relative to the client configuration. |

```toml
# Client only. Keep the gateway address in the top-level server field.
[transport]
protocol = "wss"
websocket_path = "/edge/tunnel"
dial_timeout_ms = 10000

[transport.proxy]
type = "https"
address = "proxy.example.com:8443"
user = "edge"
password_file = "proxy.pass"
# ca_file = "proxy-ca.pem"  # Set only for a private proxy CA.
```

For a chain, replace the single proxy table with the following tables. The first hop connects to the second, which connects to the gateway.

```toml
[[transport.proxy]]
type = "http"
address = "127.0.0.1:3128"

[[transport.proxy]]
type = "socks5"
address = "proxy.internal:1080"
```

**Proxy authentication happens before gateway TLS.** HTTP Basic and SOCKS5 password authentication expose credentials on an unencrypted proxy hop. Use HTTPS with a trusted certificate or an independently protected link. A rejection or timeout stops the attempt. Retries use the configured route. Restart rfrpc after changing proxy settings, password files, trust roots or the source IP.

#### Custom DNS and environment proxies

The two settings work independently. Add the desired fields to your existing `[transport]` table. Replace the example DNS and proxy addresses with ones reachable from the client.

```toml
[transport]
# Optional. Resolve only the gateway or the first proxy on this client.
dns_server = "192.168.1.1"
# Read the client's process environment at startup.
proxy_from_env = true
```

```sh
# Use the same environment for verification and startup.
export HTTPS_PROXY=https://proxy.example.com:8443
export NO_PROXY=localhost,127.0.0.1,.internal.example
rfrpc verify -c rfrpc.toml
rfrpc -c rfrpc.toml
```

**DNS scope.** `dns_server` resolves only the gateway or first proxy. Proxies resolve later hops. Backend addresses keep their usual DNS settings. A custom DNS server bypasses the system `hosts` file and has no fallback to system DNS.

**Route selection**  An explicit `transport.proxy` takes precedence over all environment variables, including exclusions. Without an explicit proxy, enabling `proxy_from_env` selects the first nonempty variable in the order below. The lowercase spelling of each variable takes precedence over uppercase.

| Tunnel | Lookup order |
|---|---|
| Default TLS TCP, WSS, QUIC | `HTTPS_PROXY` → `HTTP_PROXY` → `ALL_PROXY` |
| WebSocket, explicit plaintext TCP | `HTTP_PROXY` → `HTTPS_PROXY` → `ALL_PROXY` |

- Use `http://host:port`, `https://host:port` or `socks5://host:port`. The port is required. Optional credentials use `scheme://user:password@host:port` with special characters percent-encoded. Prefer an explicit proxy with `password_file` for credentials. Use explicit tables for private CAs or multiple hops.
- `NO_PROXY` is a comma-separated list matched against the configured gateway host and optional port. It supports `*`, IP literals, CIDR, `[::1]:7443` and domain names. Both `example.org` and `.example.org` match the domain and its subdomains. `*.example.org` matches subdomains only. IP and CIDR rules apply only to literal IPs. Exclusion checks never issue DNS queries.
- No configured proxy variable or a matching exclusion selects a direct connection. A malformed, rejected or unreachable proxy never triggers another proxy or a direct retry. QUIC rejects a selected proxy. When using a proxy, private access uses relay for `auto` and rejects `direct`.
- Run `rfrpc info -j` to inspect `custom_dns`, `proxy_from_env`, `proxy_hops` and `proxy_source`. The source is `direct`, `explicit`, `environment` or `bypass` (matched exclusion). Restart the client after changing the DNS server, proxy configuration or process environment.
- With Docker, pass the variables to the **rfrpc container**. If the gateway is a Compose service name, keep Docker DNS or make sure your custom server can resolve it. Add the service name to `NO_PROXY` to reach that gateway directly.

### QUIC

Use QUIC if both hosts can reach each other over UDP. Edit `[transport]` in both `rfrps.toml` and `rfrpc.toml`. Allow inbound UDP on gateway port 7443 or the port in `listen`. Keep each application port open for its own protocol.

```toml
[transport]
# Use this value on both hosts. Allow UDP on the gateway tunnel port.
protocol = "quic"
```

1. Remove `multiplex = false` and `encryption = "off"` on both ends. QUIC requires TLS 1.3 and multiplexing. Make sure neither `transport.proxy` nor the environment selects an outbound proxy for this gateway.
2. Verify both files and restart both programs. Run `rfrps ts -T quic` to confirm the client is online.
3. If the network blocks UDP, restore `protocol = "tcp"` on both ends, allow TCP on the tunnel port and restart. There is no automatic fallback to TCP.

For public UDP mappings, check `quic_datagrams` in `rfrps ts -T quic -j` or `rfrpc info -j`. `sent` and `received` count local datagrams, `dropped` counts local drops and `stream_packets` counts packets sent over reliable streams. The counters reset on reconnect. Use application logs to measure end-to-end packet loss.

### Compression

Set `compression` only in **`rfrpc.toml`**. Set the client default under `[transport]` and override it in individual `[[services]]` entries. Omitting both selects `"auto"`. Leave this option out of the gateway file. A private access client uses its own `[transport]` setting.

| Value | Effect | When to use it |
|---|---|---|
| `"auto"` (default) | Adjusts how often to compress based on actual savings. | Most services and mixed content. |
| `"on"` | Tries every eligible block. This can use more CPU. | Logs, text and other compressible content. |
| `"off"` | Disables compression. | Encrypted or precompressed content, or data that mixes secrets with untrusted input. |

Both `"auto"` and `"on"` can send data uncompressed. Expect little change in traffic for blocks smaller than 1 KiB, savings below 10% or a busy compressor.

This example disables compression by default and enables automatic compression only for `public-logs`.

```toml
[transport]
compression = "off"

[[services]]
name = "public-logs"
port = 6000
target = "127.0.0.1:8080"
# Explicit auto overrides the client-wide off setting.
compression = "auto"
```

To [reload](#reload) the client default or a service override, enable `local_reload` and `dynamic_services` at startup. Changes apply to new connections. Existing streams and UDP associations keep their original policy. Check mappings with `rfrps client --comp` and active connections with `rfrps conn --comp`. Use [the CLI guide](usage.md) for details.

## Connection Key and TLS

For most deployments, use **a token and automatic certificates**. Configure `[auth]` on both ends and omit `[tls]`. Use [named accounts](#tunnel-accounts) for separate credentials or port ranges. For standalone device grants, configure `[[grants]]` and omit `[auth]`.

| Scheme | Gateway | Client |
|---|---|---|
| Token with automatic certificates | Set a key under `[auth]` or `[auth.users.NAME]`. | Use the same key under `[auth]`. Set `name` for a named account only. |
| Token with [your own gateway certificate](#your-own-gateway-certificate) | Keep the token and set the gateway certificate and key in `[tls]`. | Keep the token and use `tls.ca_file` or `tls.use_system_ca` to verify the gateway. |
| [OIDC](#native-oidc-and-credential-helpers) | Configure the account's `subject`, `[auth.oidc]` and `[tls]`. | Set `auth.name`, the token source and the gateway CA. |
| [Named account with mTLS](#mixed-token-and-mtls-example) | Set the client certificate or fingerprint on the account and the client CA in `tls.ca_file`. | Put the client certificate and key in `[auth]` and the gateway CA in `[tls]`. |
| Standalone mTLS | `[tls]` + `[[grants]]` | `[tls]` |
| Plaintext SCRAM | `encryption = "off"` + `[[grants]]` | `encryption = "off"` + `[scram]` |

| Field | Required or default | Example and meaning |
|---|---|---|
| `auth.name` | Client only | Select an exact account. Omit to request global access. |
| `auth.method` | Defaults to `token` with token credentials | `token`, `mtls` or `oidc`. Choose exactly one source for a token. |
| `auth.token_file` | Key file | `"connection.key"`. A regular file with one key, optionally followed by LF or CRLF. No symlink. The client rereads the file on reconnect. The gateway reads changes with `rfrps reload users`. |
| `auth.token` | Inline key | Use the gateway's Connection Key. Protect the entire configuration file. |
| `auth.token_env` | Environment variable | `"RFRP_KEY"`. Supply the variable name only. Its value must meet the Connection Key requirements below. |
| `auth.token_command` | External key | Absolute program path and arguments as an array. Requires CLI opt-in. |
| `auth.allow_ports` | Gateway only, `["1024-65535"]` | Up to 1024 strings, e.g. `["6000", "6010-6015"]`. Inclusive, 1–65535. `[]` denies public ports. Control, dashboard and monitoring ports are reserved while in use. The port must also be free. |
| `auth.users.NAME` | Gateway only | Up to 1024 named accounts. Each supports the same credential fields as global access. Each active account must have a distinct token, certificate fingerprint or OIDC subject. |
| `enabled` | Gateway account, `true` | Set `false` to block this account. `auth.enabled` controls global access only. Named accounts have their own switches. |
| `allow_ports` | Named account, inherits global | The gateway intersects this list with `auth.allow_ports` and warns about ignored ranges. An empty intersection or `[]` allows login without public mappings. Private services still require explicit rules. |
| `cert_file`, `fingerprint` | Gateway mTLS account | Supply either the client's public PEM certificate or its SHA-256 fingerprint. A fingerprint replaces `cert_file` on the gateway only. The client still needs its certificate and key. |
| `previous_fingerprint`, `previous_der`, `renewal_der` | Named mTLS account | Temporary delivery fields generated together by `rfrps id renew-device`. See [account renewal](#mixed-token-and-mtls-example). |
| `auth.cert_file`, `auth.key_file` | mTLS account client | Client certificate chain and private key. |
| `subject` | Gateway OIDC account | Unique signed `sub` for the configured issuer. |
| `tls.mode` | `"file"` for custom TLS with accounts | Omit `[tls]` entirely for automatic token TLS. Omit `mode` for standalone mTLS grants. |
| `tls.cert_file`, `tls.key_file` | PEM file paths | On the gateway, supply the gateway certificate and private key. An mTLS client using standalone `[[grants]]` supplies its own certificate and key in these fields. |
| `tls.ca_file` | PEM | Gateway uses a client CA for mTLS. Client verifies the gateway with a CA or system roots. |
| `tls.use_system_ca` | `false` | Client only. Omit `ca_file` when using system roots. |

**Connection Key.** Use the key printed on first gateway startup or generate one with `openssl rand -base64 32`. Save the same line in both key files, including the trailing `=`. Keep the key out of command arguments.

Custom keys require at least 16 characters and at most 512 bytes. Avoid all digits, repeated short patterns, control characters and leading or trailing whitespace. You can keep the 43-character key generated by v0.1.1 during an upgrade.

**Unix permissions**  The programs create private files (`0600`). When reading an existing configuration containing the key or a referenced `auth.token_file`, they warn about shared write access and continue. The service user still needs permission to read the file.

| Example modes | v0.3.0 |
|---|---|
| `0600`, `0400` | Recommended for private credentials. |
| `0640`, `0440` | Accepted silently. Grant access only to a trusted group. |
| `0644`, `0444` | The CLI warns once at startup because other users may be able to read the key. |
| `0660`, `0666`, `0777` | Warn and continue. Other writers could modify credentials or redirect traffic. Restrict write access. |

Automatic discovery also checks the file and working directory owner. Use `-c` for an explicitly trusted host-managed file. The service user needs read access to the file and search permission on each directory in the container path. See [Docker permissions](docker.md#mounted-files).

**Automatic certificates.** For token authentication, omit `[tls]` on both ends. The gateway renews its 90-day certificate automatically and issues a new one on restart. Clients need no certificate files and keep using the same Connection Key.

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

### Tunnel accounts

The gateway supports global access and named accounts. Tunnel credentials grant access to the gateway only. The dashboard and local management interface have separate access controls.

| Client selection | Credentials checked by the gateway | Allowed public ports |
|---|---|---|
| Omit `auth.name` | Global credentials under `[auth]`. Login fails if they are absent. | Global `allow_ports` range |
| `auth.name = "office"` | Only the credentials under `[auth.users.office]` | Ports allowed by both rules. Omitting the account range inherits the global range. |

The example below enables named accounts only. The office account can request ports 6000–6099. The home account cannot publish public mappings. Both need explicit rules for private services.

```toml
# Gateway with named accounts only.
[auth]
allow_ports = ["6000-6999"]

[auth.users.office]
token_file = "office.token"
allow_ports = ["6000-6099"]

[auth.users.home]
token_file = "home.token"
allow_ports = []
```

In a **new private directory** on the gateway, run `openssl rand -base64 32 > office.token` and `openssl rand -base64 32 > home.token` separately. Give each client only its own token.

On the office client, put `office.token` next to `rfrpc.toml` and replace the existing `[auth]` table with the following settings.

```toml
[auth]
name = "office"
method = "token"
token_file = "office.token"
```

**Keep `name = "office"`.** Omitting it requests global access. This example has no global credentials, so login will fail. Even if you set `client_id = "office"`, you still need the account name.

Alternatively, place `office.token` in a new client directory and run `rfrpc -s gateway.example.net --user office --key-file office.token -m 6000:8080` there. Substitute your gateway address. On first successful registration, the client saves the account name, token file path and mapping.

- **Global access.** Set credentials directly in `[auth]` to allow global logins. Setting `allow_ports` alone only limits available ports. For named accounts only, omit the global credentials.
- **Named accounts** use independent credentials under `[auth.users.NAME]`. Once a client sets `auth.name`, only that account is checked. Authentication failures never fall back to global access. Names are case-sensitive, with 1–64 ASCII letters, digits, `.`, `_` or `-`. Quote TOML names containing dots.
- Choose a non-sensitive account name with automatic certificates. To verify the gateway before sharing the name, use a [custom gateway certificate](#your-own-gateway-certificate).
- Separate accounts isolate permissions. An account can have multiple clients with distinct instance IDs. Use `user` for shared routes and the account name in private rules. Check each rule before reusing a name.
- To give each account its own authentication method, try the [mixed token and mTLS example](#mixed-token-and-mtls-example).

To revoke an account, replace the contents of its gateway table with `enabled = false`. To rotate a token file, install a new unique token on the affected client and the gateway, then reload the gateway users. The previous login ends when the token changes. The client rereads the file on reconnect. Restart the client for inline, environment or command-based keys. Review `data.changes` and `retiredSessions` before applying.

```sh
rfrps get users
rfrps usr office -j
rfrps client -u office
rfrps proxy -u office
rfrps conn -u office
rfrps ev -u office
rfrps verify -c rfrps.toml
rfrps reload users --dry-run -j
# Replace PREVIEW_ID with data.previewId after review.
rfrps reload users --if-preview PREVIEW_ID
rfrps info -j
```

- **Expired preview.** Preview again if credentials, the configuration revision or affected sessions changed. Before enabling an account referenced by routes, review affected mappings and apply with `--if-preview`.
- **Check the result.** Run `rfrps info -j` and check `data.config.usersRevision`, `usersEnabled` and `usersDisabled`. Revoking an account disconnects all its sessions.
- **When to restart.** Restart the gateway after adding TLS requirements, changing the OIDC issuer or editing credential commands.

`rfrps users --user=` selects the global access entry. Its JSON record has `user: null`. The user list and session details show up to 64 effective port ranges. Check `allow_ports_truncated` before treating this as the full list. The gateway enforces all configured ranges. The client detail, mapping and event views show the account and authentication method captured at login.

### Mixed token and mTLS example

Copy the [gateway](examples/accounts/rfrps.toml), [office client](examples/accounts/office.toml) and [home client](examples/accounts/home.toml) into a **new private directory**. This single-host demo uses the same HTTP app on `127.0.0.1:8080` as the [sample pair](#run-the-sample-pair). Both clients dial loopback and verify the certificate for `gateway.example.net`. No DNS changes are needed.

```sh
umask 077
set -C
rfrps id init --server-name gateway.example.net --out issuer
rfrpc id req --name office --out device
# Local lab only. Across hosts verify the CSR digest independently.
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --user --name office --ca issuer --csr device/agent.csr \
  --csr-sha256 "$digest" --ports 6000 --out issued
cp issuer/gateway.pem server.crt
cp issuer/gateway-key.pem server.key
cp issuer/ca.pem ca.crt
cp issued/agent.pem office.crt
cp device/agent-key.pem office.key
openssl rand -base64 32 > home.token
rfrps verify -c rfrps.toml
rfrpc id check -c office.toml --grant issued/grant.toml
rfrpc verify -c office.toml
rfrpc verify -c home.toml
```

The gateway already binds `office` to the public leaf in `office.crt`. Keep `issued/grant.toml` for verification and renewal. Appending it would duplicate the account. Use a fingerprint instead of `cert_file` if preferred. Run `openssl x509 -in office.crt -noout -fingerprint -sha256` and copy only the value after `=` into `fingerprint`.

```sh
# Start the gateway and each client in separate terminals.
rfrps -c rfrps.toml
rfrpc -c office.toml
rfrpc -c home.toml

# After both clients connect, check each account and its allowed port.
rfrps users
rfrpc -c office.toml st -n web
rfrpc info --config=home.toml -j
curl -fsS http://127.0.0.1:6000/
curl -fsS http://127.0.0.1:7000/
```

On separate hosts, change `listen` and both `server` addresses. Keep the CA key offline, the gateway key on the gateway and the office key on the office client. Give `home.token` only to the gateway and home client. Both clients need the gateway CA. Follow the [device enrollment precautions](#device-grants) when transferring a CSR.

**Renew a named account certificate**

1. Enable `auto_renew_device = true` and set `tls.ca_file` on the client. Keep the account name and ports unchanged.
2. On the issuer, run `rfrps id renew-device` with `--grant issued/grant.toml` pointing to the original grant.
3. Replace the gateway account entry with the generated `renewal.toml` and [reload users](#tunnel-accounts).
4. Once the client reconnects with the new certificate, replace the temporary entry with the new `grant.toml` and reload users again.

### Native OIDC and credential helpers

Use the [gateway](examples/oidc/rfrps.toml) and [client](examples/oidc/rfrpc.toml) templates with a working HTTPS identity provider. Replace `gateway.example.net`, `id.example.net`, the certificate paths and claim values with your deployment's settings. The sample binds the application to gateway loopback. A connection key is sufficient for deployments without an identity provider.

1. Give the gateway a TLS certificate and set `tls.mode = "file"` on both peers. Use `tls.ca_file` or `tls.use_system_ca` on the client. OIDC requires TLS 1.3 and automatically enables multiplexing on TCP, WS, WSS and QUIC. Explicit plaintext and `multiplex = false` are rejected.
2. Set `auth.oidc.issuer` to the HTTPS issuer and `audience` to the gateway audience. Discovery and JWKS use HTTPS. In `[auth.users.studio]` set `method = "oidc"` and `subject` to the signed `sub`. On the client set `auth.name = "studio"`.
3. Configure exactly one client source below. Relative file paths start at the configuration directory. Keep secret files and the helper executable under trusted ownership.
4. Run `rfrps verify -c rfrps.toml` and `rfrpc verify -c rfrpc.toml`. These check local files and configuration offline. The gateway validates signatures and claims at login. Start the programs with `-c` and check `rfrpc info -c rfrpc.toml -j` for `oidc_expires_at` (Unix seconds while online), `oidc_refreshes` and `oidc_refresh_failures`. With an HTTP backend on the client's port 8080, run `curl -fsS http://127.0.0.1:6000/` on the gateway to test the mapping.

| Client fields under `[auth.oidc]` | Behavior |
|---|---|
| `token_file` | Store one JWT access token on a single line. The client reads it at login and renewal. Write the new file completely before replacing the old one. |
| `token_command` | Run an explicitly authorized helper for each token. Use the argument array shown below with an access-token operation. |
| `token_endpoint`, `client_id`, `client_secret_file` | Use HTTPS OAuth client credentials with HTTP Basic. The OAuth client ID is independent of the top-level rfrp ID. The secret file is read again at renewal. Optional `scope` and `audience` are sent to the token endpoint. |

`auth.oidc.ca_file` is an optional PEM trust bundle for the identity provider on the gateway and on clients using `token_endpoint`. It replaces the system roots for those requests. The client verifies the gateway separately with `tls.ca_file` or `tls.use_system_ca = true`. Certificate verification is required on both connections. Use HTTPS URLs without credentials, query strings or fragments.

**Token requirements.** Use a signed JWT access token of up to 12 KiB with `typ` set to `at+jwt` or `application/at+jwt`. ID tokens and opaque tokens are unsupported. If login fails, check issuer, audience, subject, expiry and `nbf` if present.

**Failed renewal.** Supply a token for the same identity with a later expiry before the current token expires. At expiry, the gateway disconnects the client and releases its mappings. The gateway does not check revocation online.

**External commands** require `--allow-unsafe=TokenSourceExec` on the configured process, including for `verify`. Verification and service reload never run helpers. Supply an absolute executable path and separate arguments. No shell is inserted. Return one value on standard output within 8 seconds and 64 KiB. Never pass secrets in arguments. The embedded SDK disables command execution.

```toml
[auth]
method = "token"
token_command = ["/usr/local/bin/rfrp-credential", "connection-key"]
```

For a shared key the helper runs once per enabled credential at startup. Restart to change the command. If the client receives a shutdown signal while waiting for a startup key, it cancels the helper. For OIDC, put `token_command = ["/usr/local/bin/rfrp-credential", "access-token"]` under `[auth.oidc]` and leave `auth.token`, `auth.token_file`, `auth.token_env` and `auth.token_command` unset.

## Device grants

Copy the [mTLS gateway](examples/mtls/rfrps.toml) and [mTLS client](examples/mtls/rfrpc.toml) files into a new private directory. This local demo uses a standalone `[[grants]]` entry, so omit `--user` and `[auth]`. Use your gateway's actual name in place of `edge.test` for deployment.

```sh
umask 077
# On the offline issuer
rfrps id init --server-name edge.test --out issuer
# On the client
rfrpc id req --name studio --out device
# Local lab only. Across hosts verify the CSR digest independently.
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --name studio --ca issuer --csr device/agent.csr \
  --csr-sha256 "$digest" --ports 6000 --out issued
cp issuer/gateway.pem issuer/gateway-key.pem issuer/ca.pem .
cp issued/agent.pem device/agent-key.pem .
# Append once, only to a fresh copy of the gateway example.
cat issued/grant.toml >> rfrps.toml
rfrpc id check -c rfrpc.toml --grant issued/grant.toml
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

Start `rfrps -c rfrps.toml` and `rfrpc -c rfrpc.toml` in separate terminals. With the HTTP app on 8080, check `curl -fsS http://127.0.0.1:6000/`. For separate hosts, adjust the addresses and separate the files before starting.

1. Transfer only `agent.csr` to the issuer. Confirm the 64 hexadecimal digits printed by `id req` through a separate trusted channel. Pass that verified digest to `--csr-sha256`. Keep `ca-key.pem` offline and `agent-key.pem` on the device.
2. Install the gateway certificate, key and CA beside the gateway TOML. Each grant belongs in the file once. No grant means no device admission.
3. Install `issued/agent.pem` and `issued/ca.pem` beside the client key and TOML. Check the grant and verify both configurations as shown above.

| Field in `[[grants]]` | Rule |
|---|---|
| `name` | Unique, 1–128 bytes without control characters. The identity CLI generates names of 1–63 ASCII letters, digits, dots, hyphens or underscores starting with a letter or digit. |
| `ports` | Required array of integers in 1–65535, e.g. `[6000, 6001]`. `[]` grants no public ports. |
| `fingerprint` | mTLS device leaf SHA-256, 64 hexadecimal digits, unique across grants. Use the generated grant. |
| `previous_fingerprint` | Previous device leaf SHA-256 for renewal delivery. |
| `previous_der` | Encoded previous certificate supplied by the issuer. |
| `renewal_der` | Encoded replacement certificate. Use all three renewal fields together with the new fingerprint, or omit all three. |
| `verifier_file` | Plaintext SCRAM only. Set this instead of `fingerprint`. |

For renewal, keep the original CSR and the grant for just this device. Set `auto_renew_device = true` on the client before the handover. Allow the client to write to the certificate directory.

```sh
# Run on the issuer with the original CSR, current leaf and single-device grant.
rfrps id renew-device --ca issuer --grant issued/grant.toml \
  --current issued/agent.pem --csr device/agent.csr --out next -j
```

By default the issuer skips renewal until the certificate has at most 30 days left. When issued, replace the old grant with `next/renewal.toml`, then [reload grants](#reload). Keep the device name and ports unchanged. After the client reconnects with its new certificate, replace the temporary entry with `next/grant.toml` and reload grants again. For a named account use [account renewal](#mixed-token-and-mtls-example) instead.

### Plaintext SCRAM

**This leaves application traffic unencrypted.** Use only on an independently protected network.

1. Generate credentials with `rfrps id scram --name studio --ports 6000 --out credentials`.
2. Use TCP on both ends. Set `encryption = "off"` in `[transport]` and omit `[auth]`, `[tls]`, certificate renewal and TLS reload settings.
3. Append the generated `grant.toml` once to the gateway configuration. Put `verifier.json` beside that file.
4. On the client omit `client_id` and `server_name`. Place `password.txt` beside the client configuration and add the following settings.

```toml
[scram]
# Match the gateway grant. Transfer only the generated password to the client.
username = "studio"
password_file = "password.txt"
```

Use the same naming rules as `client_id` for `scram.username`. Point `scram.password_file` to the generated `password.txt`. The password must contain 32–512 printable non-space ASCII characters, with an optional final newline. Keep each credential file private and within 4096 bytes. Use the generated `verifier.json` on the gateway without editing it.

## Dashboard and credentials

Omit `[web]` in a hand-written `rfrps.toml` to leave the dashboard disabled. To enable it locally, add the following table, **replace the password**, restart the gateway and open [http://127.0.0.1:7500/](http://127.0.0.1:7500/).

When started without a configuration for the first time, `rfrps` enables the dashboard and generates an `admin` password. Use `rfrps --no-web` on first start to skip setup. With an existing file, set `web.enabled = false`.

```toml
[web]
enabled = true
listen = "127.0.0.1:7500"
user = "admin"
password = "REPLACE_WITH_A_UNIQUE_DASHBOARD_PASSWORD"
session_minutes = 720

# Optional read-only account. Use a different username and password.
[web.viewer]
user = "auditor"
password = "REPLACE_WITH_A_DIFFERENT_PASSWORD"
```

| Field | Default | Meaning |
|---|---|---|
| `web.enabled` | `true` within a table | Set `false` to disable the listener. |
| `web.listen` | Required in table | IP and nonzero port, even when disabled. Outside loopback, HTTPS and dashboard credentials are required. |
| `web.user` | Empty | Dashboard username without a colon. Account gateways require a username and a password or password hash. |
| `web.password` | Empty | Plaintext dashboard password. Protect the file. Mutually exclusive with `password_hash`. |
| `web.password_hash` | Unset | Generated dashboard password hash. Change it with the reset command below. For a custom hash use salted Argon2id v19 with 19456–65536 KiB of memory, 2–6 iterations and parallelism 1–4. Omit `web.viewer` when using a hash. |
| `web.viewer.user`, `web.viewer.password` | No viewer | Both required together. Configure `web.user` and `web.password` first. Choose a distinct viewer name and password. |
| `web.session_minutes` | `720` | 1–10080 minutes from sign-in. Refresh does not extend the session. Restart signs everyone out. |
| `web.cert_file`, `web.key_file` | Unset | Set both PEM paths for dashboard HTTPS. Separate from the tunnel certificate. |

Open `/` or `/console/`. The Connection Key is separate from the dashboard password. Remembering a username stores only the name. Eight bad sign-in attempts from a source within a minute can block further attempts for a minute. Keep the original Host, scheme and Origin when using a reverse proxy.

For an automatically generated TOML with `password_hash`, run `rfrps admin reset -c rfrps.toml` and restart the gateway. Non-interactive startup and reset write credentials to `.rfrps-bootstrap` and `.rfrps-admin-reset` respectively. Collect them privately and remove the temporary copies. For `web.password`, edit the protected configuration and restart.

## Prometheus metrics

The native `rfrps` process can serve a separate read-only HTTP endpoint. It works with the dashboard disabled. Add this table to `rfrps.toml`, run `rfrps verify -c rfrps.toml` and restart the gateway.

```toml
[metrics]
enabled = true
# Use a free loopback port. Prometheus itself often listens on 9090.
listen = "127.0.0.1:9091"
```

| Field | Default | Behavior |
|---|---|---|
| `metrics.enabled` | `false` | Only `true` starts the listener. Embedded gateways leave metric collection to the host. |
| `metrics.listen` | `"127.0.0.1:9090"` | Loopback IP and nonzero port, including IPv6 such as `"[::1]:9091"`. An enabled listener reserves this port. Changing the listener requires a restart. |

On the gateway host, test this example with `curl -fsS http://127.0.0.1:9091/metrics`. Check `data.config.metricsListen` in `rfrps info -j`. Use `/healthz` for availability checks. Metrics require no authentication, so restrict access to trusted programs.

For Prometheus sharing the gateway's loopback interface, add this scrape job.

```yaml
scrape_configs:
  - job_name: rfrps
    static_configs:
      - targets: ["127.0.0.1:9091"]
```

With Docker Compose, run a trusted collector with `network_mode: "service:gateway"` when the gateway service is named `gateway`. Sharing a bridge network alone does not share loopback. Do not publish the metrics port. With host networking, loopback belongs to the host. Keep access local and forward samples through the collector for remote monitoring.

| Metric | What to check |
|---|---|
| `rfrp_native_uptime_seconds` | Seconds since the gateway started. |
| `rfrp_native_sessions` | Online client sessions. |
| `rfrp_native_pending_work_requests` | Requests waiting for a connection. |
| `rfrp_native_mappings`, `rfrp_native_connections` | Mappings and active connections or UDP associations grouped by `type`. |
| `rfrp_native_payload_bytes_total`, `rfrp_native_framed_bytes_total` | Application bytes and bytes including framing overhead, respectively. Filter by `direction` using `to_client` or `from_client`. |

In builds after v0.3.0, each scrape includes bytes already forwarded on open connections and excludes idle shared HTTP streams from the active count. In v0.3.0, the byte counters advance when a work stream closes. `to_client` means the gateway sent data to rfrpc. `from_client` means rfrpc sent data to the gateway. Frame totals include rfrp headers and exclude the underlying transport overhead. Neither byte counter includes SSH or direct peer-to-peer traffic.

Counters reset when the gateway restarts. Reconnecting a client preserves the totals. For traffic by port, open the [gateway dashboard](usage.md#check-a-running-service).

To chart average application bytes per second over five minutes, use this query with the job name above.

```promql
sum by (instance, direction) (rate(rfrp_native_payload_bytes_total{job="rfrps"}[5m]))
```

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

Run these commands as the user running the client. Enable `local_reload = true` and the relevant options below. Restart the client the first time you enable them. Reloads and Store writes are unavailable during [drain](usage.md#drain-and-stop-a-client).

Edit the original file, verify it and preview the change. Replace `PREVIEW_ID` with the returned `preview_id`. If it expires, preview again.

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload -c rfrpc.toml --dry-run -j
# Replace PREVIEW_ID with the ID returned by this client.
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
rfrpc status -c rfrpc.toml
```

| Change | How to apply |
|---|---|
| Client target only | Enable `local_reload`. Existing connections normally finish on the previous target. |
| Service list, ports or compression | Add `dynamic_services`. Removing a service closes its active connections. Release an old port before assigning it to a different service. |
| Client PTCP/PUDP access listeners | Add `dynamic_services` and [preview and apply](#reload-private-access-listeners) while online. |
| Gateway shared routes | `rfrps reload routes --dry-run -j` updates rules on existing listeners. Restart to open a new port, remove the last rule on a port or change its protocol or TLS termination mode. See [reload shared routes online](#reload-shared-routes-online). |
| Gateway private rules | `rfrps reload priv --dry-run -j`. See [reload gateway private rules](#reload-gateway-private-rules). |
| Client standby count or backend settings | Add `dynamic_pool` or `dynamic_backends` respectively. Backend policy changes can close active streams. |
| Global access and named accounts, including `auth.allow_ports` and `auth.users.NAME.allow_ports` | `rfrps reload users --dry-run -j`. See [tunnel accounts](#tunnel-accounts). |
| mTLS or SCRAM device grants | `rfrps reload grants --dry-run -j`. Removing a device or changing credentials disconnects that device. |
| Gateway `transport.pool_count` | `rfrps reload pool --dry-run -j`. Every client still accepting work must have enabled `dynamic_pool_limit`. Clients already withdrawn for drain are excluded. |
| Gateway HTTPS and TLS-protected TCPMUX certificates | `rfrps reload vhost --dry-run -j`. See [rotate site certificates online](#rotate-site-certificates-online). |
| Gateway tunnel certificate, private key and CAs | `rfrps reload tls --dry-run -j`. Removing a trusted client CA disconnects all mTLS sessions. Using `--reconnect` disconnects every client. |
| Restart the gateway | Examples include `listen`, `proxy_bind`, `direct_ports`, `port_limits`, `web`, `metrics`, `ssh` and the OIDC issuer. |
| Restart the client | Examples include `server`, `server_name`, `client_id`, `auth`, `store_file`, `transport.dns_server`, `transport.proxy_from_env`, `transport.proxy`, VNET, `local_reload` and the `dynamic_*` flags. |
| Restart the affected process | Examples include `log`, tunnel TLS file paths, `transport.protocol`, `transport.encryption`, `transport.multiplex` and `transport.udp`. |

Apply one group of gateway changes at a time. For example, save the `auth.allow_ports` edit on its own and run `rfrps reload users --dry-run`. If you also changed `listen`, the gateway rejects the reload. An example from a JSON file follows.

```text
Configuration reload rejected
  Field       main configuration at line 2, column 13 [listen]
  Reason      This setting is read at startup
  Action      Restore its running value or restart rfrps to apply the change.
The running configuration remains unchanged.
```

Restore `listen` to preview the account changes again, or schedule a restart to use the new address. Both `reload tls` and `reload vhost` read the files at their active paths. Restart the gateway to change certificate paths.

On the gateway replace `--dry-run` with `--if-preview ID` using `data.previewId`. Confirm the result with `rfrps info -j` and `rfrps proxies`. A timeout can occur after a change takes effect. Check the running state before retrying or restoring a saved file.

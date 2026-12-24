# Deploy rfrp with Docker

[Overview](../README.md) · [简体中文](docker_zh.md) · [Configuration](configuration.md) · [Install without Docker](usage.md#installation)

Choose the [single-host demo](#single-host-demo) to see traffic cross a tunnel in minutes. For a public gateway and a private application on separate machines, use [two hosts](#two-hosts). Both examples use Linux containers and the Compose v2 command `docker compose`. Check `docker compose version` first.

| Role | Docker Hub | GitHub Container Registry |
|---|---|---|
| Gateway | [huchengsheng/rfrps](https://hub.docker.com/r/huchengsheng/rfrps) | [ghcr.io/huchengsheng/rfrps](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrps) |
| Client | [huchengsheng/rfrpc](https://hub.docker.com/r/huchengsheng/rfrpc) | [ghcr.io/huchengsheng/rfrpc](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrpc) |

The Compose examples pin both roles to `:0.3.1`. Tags omit `v`. Both registries serve Linux AMD64, ARM64, ARMv7 and RISC-V 64 images. Each image starts its role binary, so append its flags directly.

**Use the published v0.3.1 images on both ends.** They support the TCP demo, native UDP, persistent mappings, named accounts and client-controlled compression. Compose pulls missing images automatically. [Building locally](#build-the-images) is optional.

Native tunnels cannot mix v0.3.1 with v0.2.0 or v0.1.1. [Upgrade both roles together](#operations).

```sh
docker run --rm huchengsheng/rfrps:0.3.1 --version
docker run --rm huchengsheng/rfrpc:0.3.1 --version
docker run --rm huchengsheng/rfrpc:0.3.1 help map
```

## Single-host demo

**Only TCP 6000 on the host loopback address is published.** The gateway and the HTTP server are on separate Compose networks. The client joins both. The HTTP response travels through the tunnel.

```text
127.0.0.1:6000 → gateway:6000 ⇄ TLS 1.3 ⇄ client → origin:8080
                           gateway:7443 ← client
```

Download [compose.yaml](examples/docker/compose.yaml), [rfrps.toml](examples/docker/rfrps.toml) and [rfrpc.toml](examples/docker/rfrpc.toml) into a new directory. If you already have the repository, run the Compose commands from `docs/examples/docker`. Review the files before starting.

```sh
mkdir rfrp-demo && cd rfrp-demo
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"
# Only the public templates need to be readable by the container user.
chmod 0644 rfrps.toml rfrpc.toml
docker compose config -q
docker compose config --images
docker compose up -d
curl --retry 15 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/
docker compose ps -a
docker compose exec gateway rfrps proxies -p 6000
docker compose exec gateway rfrps client --comp
docker compose exec client rfrpc status -c /etc/rfrp/rfrpc.toml
```

Expect `keygen` to exit with code 0, `gateway` to become healthy and `client` and `origin` to run. The `web` mapping should be `running` with compression set to `auto`. The gateway health check only tests the local management socket. The HTTP response `Hello through rfrp` confirms that the mapping is active and the backend is reachable.

If `docker compose config --images` shows a different version, check `RFRPS_IMAGE` and `RFRPC_IMAGE` in your shell and `.env`. Remove old overrides before starting the demo.

The one-shot `keygen` container creates a 32-byte random Connection Key in the `keys` volume. The gateway mounts it read-only. The client mounts it read-write at `/etc/rfrp` to save mappings. The TOML files supplied by Compose remain read-only. The dashboard is disabled. Keep the directory name or set a fixed Compose project name so subsequent runs find the same volume. `docker compose down` keeps it. Adding `-v` removes the key, so avoid that option if you need to reconnect existing peers.

To use a different host port, change only the middle number, for example `"127.0.0.1:16000:6000/tcp"`. Keep the container port, `auth.allow_ports` and `services.listen` aligned. To map a different backend, change `target` in the client file. Recreate the client after editing this demo.

```sh
docker compose up -d --no-deps --force-recreate client
docker compose logs --tail 50 gateway client
docker compose down
```

## Two hosts

Use separate working directories on the two Linux hosts. The commands assume a rootful Docker engine with standard UID mapping. The images run as **65532:65532** in `/etc/rfrp`. With rootless Docker or UID remapping, use the mapped host owner. Keep the key out of environment variables, Compose YAML and command arguments.

### 1. Prepare the gateway

Use [compose.gateway.yaml](examples/docker/compose.gateway.yaml) on the gateway. Start in a new directory. TCP 7443 accepts remote clients. Restrict it to the intended sources. Port 6000 stays local to the gateway host for use by a local reverse proxy or a local caller.

```sh
umask 077
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.gateway.yaml"
curl -fsSLO "$base/rfrps.toml"
python3 -c "import secrets; open('connection.key', 'x').write(secrets.token_urlsafe(32))"
# Transfer a copy of connection.key securely to the client host.
sudo install -d -m 0700 -o 65532 -g 65532 gateway
sudo install -m 0600 -o 65532 -g 65532 rfrps.toml connection.key gateway/
docker compose config -q
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
docker compose up -d
docker compose ps
docker compose exec gateway rfrps status
```

The Python command generates 32 random bytes encoded as 43 unpadded, URL-safe Base64 characters. A padded key from `openssl rand -base64 32` works on `0.3.1` but fails validation on `0.1.1`. Keep the original key in protected storage.

Only `gateway/` is mounted. After editing the downloaded file, reinstall the TOML with the same owner and permissions, then recreate the gateway. To expose the app directly, bind port 6000 to the chosen host interface, permit only expected traffic and configure application authentication and encryption first.

### 2. Connect the private host

Use [compose.client.yaml](examples/docker/compose.client.yaml) on the private host. Place the key from step 1 in this working directory as `connection.key` with mode `0600`. **Generate it only once.**

```sh
umask 077
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.client.yaml"
curl -fsSLO "$base/rfrpc.toml"
```

Edit the existing lines of `rfrpc.toml` before installing it. Replace the example hostname with the real gateway address. The supplied `origin` service remains local to this Compose project.

```toml
# At the top of the file
server = "edge.example.net:7443"
client_id = "office-a"

# In the existing [[services]] table, keep the name and listen fields.
# target = "origin:8080"
```

```sh
sudo install -d -m 0700 -o 65532 -g 65532 client
sudo install -m 0600 -o 65532 -g 65532 rfrpc.toml connection.key client/
docker compose config -q
docker compose run --rm --no-deps client verify -c /etc/rfrp/rfrpc.toml
docker compose up -d
docker compose exec client rfrpc status -c /etc/rfrp/rfrpc.toml
```

On the **gateway host** run `curl --retry 15 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/`. Once that works, replace the demo backend. After editing the downloaded client file, reinstall it in `client/` and run `docker compose up -d --force-recreate client` on the private host.

| Backend | Client `target` | Required change |
|---|---|---|
| Compose service | `"app:8080"` | Join the same Docker network. Use the service name and container port. |
| Private LAN | `"192.168.1.50:8080"` | Allow the client to reach this IP. Remove `origin` and its `depends_on` entry. |
| Docker host | `"host.docker.internal:8080"` | Docker Desktop supplies the name. On Linux Engine add the mapping below and bind the app to an interface reachable by the container. |

```yaml
# Merge into the existing client service on Linux.
services:
  client:
    extra_hosts:
      - "host.docker.internal:host-gateway"
```

Inside the client container, `127.0.0.1` is the client itself. An application bound only to the host's loopback interface is generally unreachable from a bridge network. See [Compose networking](https://docs.docker.com/compose/how-tos/networking/) and [published ports](https://docs.docker.com/engine/network/port-publishing/).

## Docker CLI

As an alternative to Compose, use the directories prepared above. Run one command per host. Replace the sample origin with a reachable LAN target first, or join the application network using `--network`. The gateway mounts its existing configuration read-only. The client directory is writable for persistent mappings.

```sh
# Gateway host. Only the control listener accepts external clients.
docker run -d --name rfrps --restart unless-stopped \
  --mount type=bind,src="$PWD/gateway",dst=/etc/rfrp,readonly \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp \
  huchengsheng/rfrps:0.3.1 -c /etc/rfrp/rfrps.toml

# Private host. The client needs no published port.
docker run -d --name rfrpc --restart unless-stopped \
  --mount type=bind,src="$PWD/client",dst=/etc/rfrp \
  huchengsheng/rfrpc:0.3.1 -c /etc/rfrp/rfrpc.toml
```

For automatic gateway setup use a **new writable named volume**. Stop the manual gateway first if it occupies the same ports. The generated file allows a wider range of ports than the examples. Only publish the mappings you need. Wait for the first launch to finish, read the bootstrap file in a private terminal, save the credentials securely and remove the temporary copy after collection.

```sh
docker run -d --name rfrps-auto -v rfrps-state:/etc/rfrp \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp huchengsheng/rfrps:0.3.1
docker exec rfrps-auto cat /etc/rfrp/.rfrps-bootstrap
```

## Persist dynamic mappings

To save mappings with `rfrpc store`, mount the directory containing `store_file` **read-write**. Allow the container user to enter, read and write that directory. A read-only mount is enough for static configuration. See [Store settings](configuration.md#persistent-mappings).

### One writable directory

The [two-host client](examples/docker/compose.client.yaml) mounts `./client` at `/etc/rfrp` with write access. In the **mounted** `client/rfrpc.toml`, uncomment these three lines above `[auth]`. The single-host demo uses the same settings in `./rfrpc.toml`.

```toml
local_reload = true
dynamic_services = true
store_file = "routes.store"
```

After the first save, look for `./client/routes.store` on the client host or in the `keys` volume for the single-host demo. The default container user is `65532:65532`. To keep configuration and keys read-only, use a separate writable directory for the Store.

### Startup write check

If startup reports a read-only directory for `store_file` or frp mode's `store.path`, existing valid mappings can run but changes cannot be saved. If the Store file is unreadable, fix access before starting the client.

1. Run these commands from the client's Compose directory. Replace `/etc/rfrp` if you chose another location.

   ```sh
   docker compose exec client id
   docker compose exec client stat -c '%u:%g %a %n' /etc/rfrp
   ```

2. Allow that user to enter, read and write the matching host directory. Remove `:ro` from that mount or set its `read_only` to `false`. Mount options do not change host file ownership.
3. Run `docker compose up -d --force-recreate client`, then check `docker compose logs --tail 50 client` for warnings.

To keep the configuration read-only, declare `client_state` under the top-level Compose `volumes` key, mount `client_state:/var/lib/rfrp` on the client and set `store_file = "/var/lib/rfrp/routes.store"`. Make sure the container user can write to the volume. Files saved only inside the container disappear when you recreate it.

To add a second mapping, set `allow_ports = ["6000", "6001"]` under `[auth]` in the mounted gateway configuration. Add `- "127.0.0.1:6001:6001/tcp"` to the gateway's `ports` list. Keep the original mapping on 6000. Run these commands from the corresponding Compose directories.

```sh
# Gateway host, then client host. In the demo, run both in the same directory.
docker compose up -d --force-recreate gateway
docker compose up -d --force-recreate client
# On the client, wait until web is running before adding extra.
docker compose exec client rfrpc st web
docker compose exec client rfrpc store add extra 6001:origin:8080 --dry-run
docker compose exec client rfrpc store add extra 6001:origin:8080
docker compose exec client rfrpc store ls -j
docker compose exec client rfrpc st extra
# Check on the gateway host.
curl -fsS http://127.0.0.1:6001/
```

Mount the entire Store directory. Mounting `routes.store` as a single file can prevent saves. Include the Store file and named volume in your backups.

## WebSocket tunnels and outbound proxies

Use the same [WebSocket transport](configuration.md#websocket-and-wss) in both configuration files. WS and WSS keep the existing TCP tunnel port. For WSS, pass the TLS connection through to rfrps. For path-based HTTP routing, use `websocket` with HTTP/1.1 Upgrade forwarding.

Set [outbound proxies](configuration.md#outbound-proxies) in the client container's configuration. Mount any password file or private proxy CA read-only, for example at `/etc/rfrp/proxy.pass` and `/etc/rfrp/proxy-ca.pem`. The first proxy must be reachable from the client container. Only set `source_ip` to an IP assigned inside that container. After restarting, run `docker compose exec gateway rfrps ts`.

## QUIC tunnel

For the two-host example, set `protocol = "quic"` under `[transport]` in both configurations. Add the table if it is missing. In the gateway Compose file replace `"7443:7443/tcp"` with the entry below. Keep the mapped application ports and dashboard settings unchanged.

```yaml
# Native QUIC control and work streams share this UDP port.
- "7443:7443/udp"
```

Allow UDP 7443 from your clients, recreate both containers and run `docker compose exec gateway rfrps ts -T quic`. The client needs no published tunnel port. See [QUIC configuration and rollback](configuration.md#quic).

## UDP mappings

Use `0.3.1` on both peers for native UDP. Add the entry below to the gateway service’s `ports` list. Keep the tunnel port and choose the host IP for your intended access scope.

```yaml
# Only local callers can reach the forwarded UDP port.
- "127.0.0.1:6000:6000/udp"
```

Use the [UDP configuration](configuration.md#udp-forwarding) with a target reachable inside the client container. Run `docker compose up -d` after changing published ports.

## Mounted files

For a configuration managed by a different host user, specify `command: ["-c", "/etc/rfrp/rfrps.toml"]` in the gateway service. Use `rfrpc.toml` on the client. Mount the configuration directory read-only if the process does not need to save changes. A read-only mount still requires permission to enter the directory and read the files.

If the gateway keeps restarting, check access using an independent container with the same service settings. This example uses the two-host gateway service. It prints ownership and modes without printing credentials.

```sh
docker compose run --rm --no-deps --entrypoint id gateway
docker compose run --rm --no-deps --entrypoint stat gateway -c '%u:%g %a %n' /etc/rfrp /etc/rfrp/rfrps.toml
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
```

Use `0600` files owned by the service user, or `0640` files and a `0750` directory shared with a trusted group that includes the service user. The published `0.1.1` rejects group- or world-writable Connection Key files. Version `0.3.1` warns about unsafe key permissions and leaves mounted files unchanged. The OS must still permit reads and directory traversal. Initial setup needs a writable directory. See [Connection Key permissions](configuration.md#connection-key-and-tls).

## Build the images

To test local changes, run these commands with Docker BuildKit from the [source checkout](usage.md#build-from-source). For two hosts, build the corresponding image from the same revision on each host or transfer the images through your own registry.

```sh
# Build each role from the same checkout.
docker build --target server -t rfrps:local .
docker build --target client -t rfrpc:local .
docker run --rm rfrps:local --version
docker run --rm rfrpc:local --version
```

Use a separate Compose project for the source demo. Stop the published demo first if it already uses port 6000. Continue in the same shell from the repository root.

```sh
cd docs/examples/docker
export RFRPS_IMAGE=rfrps:local RFRPC_IMAGE=rfrpc:local
export COMPOSE_PROJECT_NAME=rfrp-source-demo
docker compose config --images
docker compose up -d
curl --retry 15 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/
docker compose exec gateway rfrps client --comp
docker compose exec client rfrpc -c /etc/rfrp/rfrpc.toml st -n web
```

`RFRPS_IMAGE` selects the gateway and key generator. `RFRPC_IMAGE` selects the client. Keep these variables in the shell for subsequent commands. For the two-host examples set `RFRPS_IMAGE` on the gateway host and `RFRPC_IMAGE` on the private host before running Compose. To return to the published demo, run `docker compose down` in the source demo directory and then `unset RFRPS_IMAGE RFRPC_IMAGE COMPOSE_PROJECT_NAME`.

## Back up mounted data

Stop the client before the gateway to pause writes. For the [two-host setup](#two-hosts), run `docker compose stop client` on the private host and `docker compose stop gateway` on the gateway. Follow the [directory backup and restore steps](usage.md#offline-backup-on-linux) for the bind mounts `./client` and `./gateway`. Save the Compose files and any secrets or certificates mounted separately.

The [single-host demo](#single-host-demo) keeps the connection key and optional Store in the `keys` volume. The split layout can put the Store in `client_state`. Back up those volumes using your volume backup system in addition to saving the TOML files. Keep the original volumes until you have verified the restored deployment. Avoid `docker compose down -v` because it deletes the project's volumes.

Restore data before starting the gateway and then the client. Keep the same Compose project name to reuse existing volumes. Check that UID 65532 can read the credentials and write the Store directory. Run `docker compose exec gateway rfrps status` and send a request through the restored mapping.

## Operations

For [named tunnel accounts](configuration.md#tunnel-accounts), use `0.3.1` on both hosts. Place each client’s token only on that client and the gateway. In the two-host setup, install `office.token` next to the TOML files on both hosts. Replace the sample `[auth]` table on each side with its block below. Leave the gateway port publication and the client mapping unchanged.

```toml
# Gateway /etc/rfrp/rfrps.toml
[auth.users.office]
token_file = "office.token"
allow_ports = ["6000"]
```

```toml
# Client /etc/rfrp/rfrpc.toml
[auth]
name = "office"
token_file = "office.token"
```

```sh
# Run on the gateway host after both services start.
docker compose exec gateway rfrps usr office
docker compose exec gateway rfrps client -u office
```

- **Dashboard.** The generated listener is `127.0.0.1:7500` inside the container. Publishing that port alone will not reach it. For browser access, configure [web credentials and HTTPS](configuration.md#dashboard-and-credentials) on `0.0.0.0:7500` inside the gateway, mount the matching certificate and key and add `"127.0.0.1:7500:7500/tcp"` to its ports. Visit the certificate hostname via the local host binding or an SSH tunnel.
- **Native upgrade.** To upgrade from v0.2.0 or v0.1.1, back up your configuration and data, then stop all native clients. Set both image tags to `0.3.1`. Start the gateway first, then the clients.
- **Compression.** Review [configuration changes](usage.md#upgrade-and-rollback) before replacing the images. On `0.3.1`, set [compression](configuration.md#compression) only in the client's `/etc/rfrp/rfrpc.toml`. Omitting the client setting selects `auto`. In the single-host demo, run `docker compose exec gateway rfrps client --comp` to inspect each mapping.
- **Update.** Save the configuration, private key and previous image tags. Change both pinned versions, run `docker compose pull` and `docker compose up -d` on the gateway first and then the private host. Check `rfrps proxies` and a real request. Revert both tags and matching configuration if necessary. Keep named volumes.
- **Startup errors.** Inspect `docker compose logs --tail 50`. For permission errors, check the mounted directory owner, file mode and container UID. Read-only mounts require pre-existing configuration and prevent automatic writes such as device certificate renewal. For connection errors, check port 7443 from the client, then gateway authorization, Docker port publishing and reachability of `target` in that order.

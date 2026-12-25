# Deploy rfrp with Docker

[Overview](../README.md) · [简体中文](docker_zh.md) · [Configuration](configuration.md) · [Binary install](usage.md#installation)

[Single-host demo](#single-host-demo) · [Two hosts](#two-hosts) · [Docker CLI](#docker-cli) · [Dynamic mappings](#persist-dynamic-mappings) · [QUIC / UDP](#udp-mappings) · [Operations](#operations)

| Role | Docker Hub | GitHub Container Registry |
|---|---|---|
| Gateway (server) | [`huchengsheng/rfrps:0.3.1`](https://hub.docker.com/r/huchengsheng/rfrps) | [`ghcr.io/huchengsheng/rfrps:0.3.1`](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrps) |
| Client | [`huchengsheng/rfrpc:0.3.1`](https://hub.docker.com/r/huchengsheng/rfrpc) | [`ghcr.io/huchengsheng/rfrpc:0.3.1`](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrpc) |

- Supported platforms: `linux/amd64`, `linux/arm64`, `linux/arm/v7`, `linux/riscv64`.
- Containers run as UID/GID **`65532:65532`** in `/etc/rfrp` with `rfrps` / `rfrpc` as entrypoint—pass CLI flags directly after the image name.
- Run matching versions (`:0.3.1`) on both ends in native mode.

## Single-host demo

Try an end-to-end tunnel on one machine (publishes only `127.0.0.1:6000` on the host and generates a disposable Connection Key automatically):

```text
127.0.0.1:6000 → gateway:6000 ⇄ TLS 1.3 (gateway:7443) ⇄ client → origin:8080
```

With a checkout, go to `docs/examples/docker` and start at `docker compose up -d`. Alternatively, download all three templates into a new directory.

```sh
mkdir rfrp-demo && cd rfrp-demo
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"

docker compose up -d
curl --retry 10 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/
```

`Hello through rfrp` confirms that traffic traversed the tunnel. Inspect mappings with `docker compose exec gateway rfrps proxies`, and stop with `docker compose down` when finished (adding `-v` also removes the generated key volume).

## Two hosts

For a real two-machine deployment, grant mounted files to container UID `65532:65532` and keep secrets in files rather than environment variables or `compose.yaml`.

### 1. Prepare the gateway

On the public server, download [compose.gateway.yaml](examples/docker/compose.gateway.yaml) and [rfrps.toml](examples/docker/rfrps.toml), generate one shared `connection.key`, and copy `connection.key` securely to the client machine:

```sh
umask 077
mkdir -m 700 rfrp-gateway && cd rfrp-gateway || exit 1
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.gateway.yaml"
curl -fsSLO "$base/rfrps.toml"
openssl rand -base64 32 > connection.key

sudo install -d -m 0700 -o 65532 -g 65532 gateway
sudo install -m 0600 -o 65532 -g 65532 rfrps.toml connection.key gateway/
docker compose up -d
docker compose exec gateway rfrps status
```

> By default, the template binds `- "127.0.0.1:6000:6000/tcp"` on the host (ready for a local Nginx/Caddy reverse proxy). To expose port `6000` publicly, secure your app first and update the host port binding in `compose.yaml`.

### 2. Connect the private host

On the private host, download [compose.client.yaml](examples/docker/compose.client.yaml) and [rfrpc.toml](examples/docker/rfrpc.toml), and place the gateway's `connection.key` in this folder:

```sh
mkdir -m 700 rfrp-client && cd rfrp-client || exit 1
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.client.yaml"
curl -fsSLO "$base/rfrpc.toml"
```

Edit `rfrpc.toml` to point `server` at your gateway and set `target` under `[[services]]` for where your backend runs:

```toml
server = "203.0.113.10:7443"
client_id = "office-a"
```

| Where your backend runs | Example `target` | Notes |
|---|---|---|
| Another container | `"app:8080"` | Join the client and `app` to the same Docker network. Use the service name and container port. |
| Another LAN machine | `"192.168.1.50:8080"` | Ensure the client container can route to that LAN IP. |
| The Docker host itself | `"host.docker.internal:8080"` | On Linux Docker Engine, add `extra_hosts: ["host.docker.internal:host-gateway"]` to `client`, and bind the app to a container-reachable interface (not just host `127.0.0.1`). |

When removing the demo `origin` service, also remove `depends_on: [origin]` from `client` and point `target` to the real backend. If you rename the service to `app` in this Compose project, you can instead change the dependency to `depends_on: [app]`. Install the files and validate before starting.

```sh
sudo install -d -m 0700 -o 65532 -g 65532 client
sudo install -m 0600 -o 65532 -g 65532 rfrpc.toml connection.key client/
docker compose config --quiet && docker compose up -d
docker compose exec client rfrpc status -c /etc/rfrp/rfrpc.toml
```

## Docker CLI
Choose one gateway command. For option B, run each command on the corresponding host. A standalone client cannot resolve the Compose demo name `origin` by default. Set `target` to a backend reachable from the container. For option A, securely transfer the generated key to the client and remove `.rfrps-bootstrap` once you have saved the credentials.
You can also run containers directly without Compose:

```sh
# Option A: Auto-bootstrap a gateway with a writable named volume and read .rfrps-bootstrap
docker run -d --name rfrps --restart unless-stopped -v rfrps-state:/etc/rfrp \
  -p 7443:7443/tcp -p 6000:6000/tcp huchengsheng/rfrps:0.3.1
docker exec rfrps cat /etc/rfrp/.rfrps-bootstrap
```

```sh
# Option B: Mount the gateway/ and client/ directories prepared above
docker run -d --name rfrps --restart unless-stopped \
  --mount type=bind,src="$PWD/gateway",dst=/etc/rfrp,readonly \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp huchengsheng/rfrps:0.3.1 -c /etc/rfrp/rfrps.toml

docker run -d --name rfrpc --restart unless-stopped \
  --mount type=bind,src="$PWD/client",dst=/etc/rfrp \
  huchengsheng/rfrpc:0.3.1 -c /etc/rfrp/rfrpc.toml
```

## Persist dynamic mappings

For the two-host Compose setup, edit the mounted `gateway/rfrps.toml` and `client/rfrpc.toml`. Changing only the downloaded copies has no effect. If reinstalling from the originals, preserve current keys and saved settings. See [Persistent mappings](configuration.md#persistent-mappings).

### One writable directory

Uncomment these three lines at the top of your mounted `rfrpc.toml` and mount the containing directory (not just the single file) read-write for UID `65532`:

```toml
local_reload = true
dynamic_services = true
store_file = "routes.store"
```

On the gateway, set `allow_ports = ["6000-6001"]`, allow 6001 for the named account if applicable and add `- "127.0.0.1:6001:6001/tcp"` under `ports`. Run `docker compose up -d --force-recreate gateway` there, then `docker compose up -d --force-recreate client` on the private host. Recreation interrupts active connections.

With the demo backend, run `docker compose exec client rfrpc store add extra 6001:origin:8080`. If you replaced it with `app`, use `docker compose exec client rfrpc store add extra 6001:app:8080` instead.

### Startup write check

If the Store file is in `/etc/rfrp` and the mount is read-only (`:ro`), `rfrpc` logs `Store write check failed` at startup. Either remove `:ro` or mount a dedicated writable volume at `/var/lib/rfrp` with `store_file = "/var/lib/rfrp/routes.store"`. Inspect ownership inside the container with:

```sh
docker compose exec client id
docker compose exec client stat -c '%u:%g %a %n' /etc/rfrp
```

## WebSocket tunnels and outbound proxies

- **WebSocket / WSS**: Set `protocol = "websocket"` or `"wss"` under `[transport]` on both ends (reuses the TCP tunnel port; see [WebSocket and WSS](configuration.md#websocket-and-wss)).
- **Outbound proxies**: Configure `[transport.proxy]` in `rfrpc.toml` and mount any `proxy.pass` or private proxy CA read-only into `/etc/rfrp/` (see [Outbound proxies](configuration.md#outbound-proxies)).

## QUIC tunnel

Set `protocol = "quic"` under `[transport]` on both ends and publish UDP `7443` instead of TCP on the gateway:

```yaml
- "7443:7443/udp"
```

Open UDP `7443` in your firewall, recreate both containers, and verify with `docker compose exec gateway rfrps ts -T quic` (see [QUIC](configuration.md#quic)).

## UDP mappings

Point `target` to a UDP service. To forward UDP traffic, configure `type = "udp"` on the client (see [UDP forwarding](configuration.md#udp-forwarding)) and publish the `/udp` port explicitly on the gateway:

```yaml
- "6000:6000/udp"
```

## Mounted files

When another host user manages configuration files, pass `-c /etc/rfrp/rfrps.toml` explicitly and ensure UID `65532` can traverse the directory and read the files (`0600` owned by `65532` or `0640` for a trusted group; see [Connection Key and TLS](configuration.md#connection-key-and-tls)). Diagnose restart loops with:

```sh
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
```

## Build the images

From the root of a [source checkout](usage.md#build-from-source), build local images with BuildKit:

```sh
docker build --target server -t rfrps:local .
docker build --target client -t rfrpc:local .
```

To run the Compose demo against local builds: `RFRPS_IMAGE=rfrps:local RFRPC_IMAGE=rfrpc:local docker compose -f docs/examples/docker/compose.yaml up -d`.

## Back up mounted data

Stop `client` then `gateway`, and copy `./client`, `./gateway`, `compose.yaml`, plus any named volumes holding keys or `routes.store` to a private backup location (see [Offline backup on Linux](usage.md#offline-backup-on-linux)). Never run `docker compose down -v` before verifying your backup.

## Operations

- **Web dashboard**: Binding `127.0.0.1:7500` inside a container is not reachable from the host via `-p`. Configure HTTPS certificates and credentials under `[web]` (see [Dashboard and credentials](configuration.md#dashboard-and-credentials)), listen on `0.0.0.0:7500` inside the container, and publish `- "127.0.0.1:7500:7500/tcp"`.
- **Multi-account & compression**: See [Tunnel accounts](configuration.md#tunnel-accounts) for per-client credentials and port ranges; configure [compression](configuration.md#compression) on the client only.
- **Upgrades**: Back up first, update both image tags together (e.g., `:0.3.1`), and run `docker compose pull && docker compose up -d` on the gateway then the client (see [Upgrade and rollback](usage.md#upgrade-and-rollback)).
- **Troubleshooting**: Check `docker compose logs --tail 50`, verify UID `65532` file permissions, test TCP/UDP `7443` reachability, confirm `allow_ports`, and test reaching `target` from inside the client network.

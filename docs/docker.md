# Deploy rfrp with Docker

[Overview](../README.md) · [简体中文](docker_zh.md) · [Configuration](configuration.md) · [Install without Docker](usage.md#installation)

Choose the [single-host demo](#single-host-demo) to see traffic cross a tunnel in minutes. For a public gateway and a private application on separate machines, use [two hosts](#two-hosts). Both examples use Linux containers and the Compose v2 command `docker compose`. Check `docker compose version` first.

| Role | Docker Hub | GitHub Container Registry |
|---|---|---|
| Gateway | [huchengsheng/rfrps](https://hub.docker.com/r/huchengsheng/rfrps) | [ghcr.io/huchengsheng/rfrps](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrps) |
| Client | [huchengsheng/rfrpc](https://hub.docker.com/r/huchengsheng/rfrpc) | [ghcr.io/huchengsheng/rfrpc](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrpc) |

Use `:0.1.1` to pin this release. `:latest` follows the latest stable release. Tags omit `v`. Both registries serve Linux AMD64, ARM64, ARMv7 and RISC-V 64 images. Both include `rfrp-backup`. The image entrypoint is the role binary, so append its flags directly.

```sh
docker run --rm huchengsheng/rfrps:0.1.1 --version
docker run --rm huchengsheng/rfrpc:0.1.1 help map
docker run --rm --entrypoint rfrp-backup huchengsheng/rfrps:0.1.1 --help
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
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/examples/docker
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"
# Only the public templates need to be readable by the container user.
chmod 0644 rfrps.toml rfrpc.toml
docker compose config -q
docker compose up -d
docker compose ps -a
docker compose exec gateway rfrps proxies -p 6000
docker compose exec client rfrpc status -c /config/rfrpc.toml
curl --retry 10 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/
```

Expect `keygen` to exit with code 0, `gateway` to become healthy and `web` to show `running`. The response should be `Hello through rfrp`. Health checks test the local management socket. A successful HTTP request checks the application path.

The one-shot `keygen` container creates a 32-byte random Connection Key in the `keys` volume. The peers mount it read-only. The dashboard is disabled. Keep the directory name or set a fixed Compose project name so subsequent runs find the same volume. `docker compose down` keeps it. Adding `-v` removes the key, so avoid that option if you need to reconnect existing peers.

To use a different host port, change only the middle number, for example `"127.0.0.1:16000:6000/tcp"`. Keep the container port, `auth.allow_ports` and `services.listen` aligned. To map a different backend, change `target` in the client file. Recreate the client after editing this demo.

```sh
docker compose up -d --no-deps --force-recreate client
docker compose logs --tail 50 gateway client
docker compose down
```

## Two hosts

Use separate working directories on the two Linux hosts. The following commands assume a rootful Docker engine with standard UID mapping. The images run as **65532:65532** in `/etc/rfrp`. With rootless Docker or UID remapping, use the mapped host owner instead. The examples use private files compatible with v0.1.0. Do not pass a key in an environment variable, Compose YAML or command argument.

### 1. Prepare the gateway

Use [compose.gateway.yaml](examples/docker/compose.gateway.yaml) on the gateway. Start in a new directory. TCP 7443 accepts remote clients. Restrict it to the intended sources. Port 6000 stays local to the gateway host for use by a local reverse proxy or a local caller.

```sh
umask 077
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.gateway.yaml"
curl -fsSLO "$base/rfrps.toml"
python3 -c "import secrets; open('connection.key', 'x').write(secrets.token_urlsafe(32))"
# Transfer a copy of connection.key securely to the client host.
sudo install -d -m 0700 -o 65532 -g 65532 gateway
sudo install -m 0600 -o 65532 -g 65532 rfrps.toml connection.key gateway/
docker compose config -q
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
docker compose up -d
docker compose exec gateway rfrps status
```

Keep the original key in protected storage. Editing the downloaded `rfrps.toml` later requires copying it into `gateway/` again. Only that directory is mounted. To expose the app directly, bind port 6000 to the chosen host interface, permit only expected traffic and configure application authentication and encryption first.

### 2. Connect the private host

Use [compose.client.yaml](examples/docker/compose.client.yaml) on the private host. Place the key from step 1 in this working directory as `connection.key` with mode `0600`. **Generate it only once.**

```sh
umask 077
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/examples/docker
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

On the **gateway** run `curl -fsS http://127.0.0.1:6000/`. Once that works, replace the demo backend.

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

As an alternative to Compose, use the directories prepared above. Run one command per host. Replace the sample origin with a reachable LAN target first, or join the application network using `--network`. The examples use a private configuration directory mounted read-only.

```sh
# Gateway host. Only the control listener accepts external clients.
docker run -d --name rfrps --restart unless-stopped \
  --mount type=bind,src="$PWD/gateway",dst=/etc/rfrp,readonly \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp \
  huchengsheng/rfrps:0.1.1 -c /etc/rfrp/rfrps.toml

# Private host. The client needs no published port.
docker run -d --name rfrpc --restart unless-stopped \
  --mount type=bind,src="$PWD/client",dst=/etc/rfrp,readonly \
  huchengsheng/rfrpc:0.1.1 -c /etc/rfrp/rfrpc.toml
```

For automatic gateway setup use a **new writable named volume**. The generated file allows a wider range of ports than the examples. Only publish the mappings you need. Read the bootstrap file in a private terminal, save the credentials securely and remove the temporary copy after collection.

```sh
docker run -d --name rfrps-auto -v rfrps-state:/etc/rfrp \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp huchengsheng/rfrps:0.1.1
docker exec rfrps-auto cat /etc/rfrp/.rfrps-bootstrap
```

## Mounted files

For a configuration managed by a different host user, specify `command: ["-c", "/etc/rfrp/rfrps.toml"]` in the gateway service. Use `rfrpc.toml` on the client. Mount the configuration directory read-only if the process does not need to save changes. A read-only mount still requires permission to enter the directory and read the files.

If the gateway keeps restarting, check access using an independent container with the same service settings. This example uses the two-host gateway service. It prints ownership and modes without printing credentials.

```sh
docker compose run --rm --no-deps --entrypoint id gateway
docker compose run --rm --no-deps --entrypoint stat gateway -c '%u:%g %a %n' /etc/rfrp /etc/rfrp/rfrps.toml
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
```

For v0.1.0, use the private file layout in [step 1](#1-prepare-the-gateway). Starting with v0.1.1, a dedicated trusted group can read the key with `0640` and traverse its directory with `0750`. The service must belong to that group. See [Connection Key permissions](configuration.md#connection-key-and-tls).

## Build the images

From the [source checkout](usage.md#build-from-source), run these commands with Docker BuildKit. Each target includes the matching binary and `rfrp-backup`. To test a local build in the demo, change both the `keygen` and `gateway` images to `rfrps:local` and the `client` image to `rfrpc:local`.

```sh
# Build each role from the same checkout.
docker build --target server -t rfrps:local .
docker build --target client -t rfrpc:local .
docker run --rm rfrps:local --version
docker run --rm rfrpc:local --version
```

## Operations

- **Dashboard.** The generated listener is `127.0.0.1:7500` inside the container. Publishing that port alone will not reach it. For browser access, configure [web credentials and HTTPS](configuration.md#dashboard-and-credentials) on `0.0.0.0:7500` inside the gateway, mount the matching certificate and key and add `"127.0.0.1:7500:7500/tcp"` to its ports. Visit the certificate hostname via the local host binding or an SSH tunnel.
- **Update.** Save the configuration, private key and previous image tags. Change both pinned versions, run `docker compose pull` and `docker compose up -d` on the gateway first and then the private host. Check `rfrps proxies` and a real request. Revert both tags and matching configuration if necessary. Keep named volumes.
- **Startup errors.** Inspect `docker compose logs --tail 50`. For permission errors, check the mounted directory owner, file mode and container UID. Read-only mounts require pre-existing configuration and prevent automatic writes such as device certificate renewal. For connection errors, check port 7443 from the client, then gateway authorization, Docker port publishing and reachability of `target` in that order.

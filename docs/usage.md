# Install and run rfrp

[Overview](../README.md) · [简体中文](usage_zh.md) · [Configuration](configuration.md) · [Docker](docker.md) · [frp mode](frp.md) · [Examples](examples/README.md)

[Start](#first-startup) · [Mappings](#map-tcp-ports) · [Status](#check-a-running-service) · [API](#read-only-gateway-api) · [Maintenance](#drain-and-stop-a-client) · [Backup](#offline-backup-on-linux) · [Troubleshooting](#troubleshooting)

## Installation

Install `rfrps` on the **gateway** and `rfrpc` on the **private host**. Allow the client to reach TCP port 7443 on the gateway by default. Open the ports you want visitors to use separately. For example, if you publish a website on TCP 6000, visitors open `http://gateway.example.net:6000/`.

| Deployment | Start here |
|---|---|
| Linux, Windows, macOS, BSD or Android | [v0.3.1 archives](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1) · [All releases](https://github.com/HuChengSheng/rfrp/releases) |
| Debian 12 or Rocky Linux 9, x86_64 | [Signed APT and DNF repositories](#signed-linux-repositories) or [individual packages](#deb-and-rpm) |
| Containers | [Docker Hub, GHCR and Compose](docker.md) |
| Custom builds | [Build from source](#build-from-source) |

Installation examples use **v0.3.1**. In native mode, [upgrade both ends together](#upgrade-and-rollback). Use [frp mode](frp.md) to connect to an official frp endpoint.

### Check the installed version

Run the applicable command on each host. Both programs should report **0.3.1** first. The second number, **0.72.0**, identifies the supported frp protocol baseline.

```text
$ rfrps --version
rfrps 0.3.1 (frp compatibility 0.72.0)
$ rfrpc --version
rfrpc 0.3.1 (frp v0.72.0)
```

After downloading an archive, follow the steps below to verify it against the [v0.3.1 SHA-256 checksums](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrp_sha256_checksums.txt).

### Choose an archive

Use `uname -s` and `uname -m` on Unix. Choose `amd64` for `x86_64` and `arm64` for `aarch64` or Apple Silicon. Windows archives use ZIP. Other platforms use tar.gz. Extract both programs and open the included README for links to the matching guides. To try the [TCP and UDP demo](examples/README.md#run-a-local-demo), get the examples from the same Git tag.

| OS | Architecture suffixes |
|---|---|
| Linux | `amd64`, `arm64`, `arm`, `arm_hf`, `riscv64`, `loong64`, `mips_hf`, `mipsle_hf`, `mips64`, `mips64le` |
| Windows | `amd64`, `arm64` |
| macOS (`darwin`) | `arm64`, `amd64` |
| FreeBSD, OpenBSD | `amd64`, `arm64` |
| Android 9+ | `arm64` (CLI) |

Linux builds use glibc and libgcc. ARMv5TE uses `arm` (soft float), ARMv7 uses `arm_hf` (hard float). The 32-bit MIPS builds require hard float. On musl or older glibc systems, use a [container](docker.md) or build for the target environment.

**Linux and macOS.** Run in a new download directory. Change `platform` to match your host. The commands check the selected file against the published SHA-256 list before extracting. Install the role you need.

```sh
(
  set -eu
  version=0.3.1
  platform=linux_amd64  # e.g. linux_arm64 or darwin_arm64
  base="https://github.com/HuChengSheng/rfrp/releases/download/v$version"
  dir="rfrp_${version}_$platform"
  curl -fsSLO "$base/$dir.tar.gz"
  curl -fsSLO "$base/rfrp_sha256_checksums.txt"
  awk -v file="$dir.tar.gz" '$2 == file {print; n++} END {exit n != 1}' rfrp_sha256_checksums.txt > selected.sha256
  if command -v sha256sum >/dev/null; then
    sha256sum -c selected.sha256
  else
    shasum -a 256 -c selected.sha256
  fi
  tar -xzf "$dir.tar.gz"
  # On the private host. Use rfrps instead on the gateway.
  sudo install -m 0755 "$dir/rfrpc" /usr/local/bin/rfrpc
  rfrpc --version
)
```

**Windows PowerShell.** In a new directory, select `windows_arm64` on Windows on ARM. After extraction use `.\rfrps.exe` or `.\rfrpc.exe`, or put the extracted directory on your user PATH.

```powershell
$base = "https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1"
$dir = "rfrp_0.3.1_windows_amd64"
Invoke-WebRequest "$base/$dir.zip" -OutFile "$dir.zip"
Invoke-WebRequest "$base/rfrp_sha256_checksums.txt" -OutFile "checksums.txt"
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath "$dir.zip").Hash.ToLowerInvariant()
if (-not ([IO.File]::ReadAllLines("$PWD/checksums.txt") -contains "$hash  $dir.zip")) { throw "SHA-256 mismatch" }
Expand-Archive -LiteralPath "$dir.zip" -DestinationPath .
Set-Location -LiteralPath $dir
.\rfrpc.exe --version
```

### DEB and RPM

Choose a single package for each role. The following files are for **x86_64**. Check the [SHA-256 list](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrp_sha256_checksums.txt) before installing. To use repository signature checks and normal package upgrades, [configure the software source](#signed-linux-repositories).

| Platform | Client | Gateway |
|---|---|---|
| Debian 12 | [rfrpc.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc_0.3.1-1_amd64.deb) | [rfrps.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps_0.3.1-1_amd64.deb) |
| Rocky Linux 9 | [rfrpc.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc-0.3.1-1.el9.x86_64.rpm) | [rfrps.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps-0.3.1-1.el9.x86_64.rpm) |

```sh
# Debian 12. Choose the role for this host.
sudo apt install ./rfrpc_0.3.1-1_amd64.deb
sudo apt install ./rfrps_0.3.1-1_amd64.deb

# Rocky Linux 9. Choose the role for this host.
sudo dnf install ./rfrpc-0.3.1-1.el9.x86_64.rpm
sudo dnf install ./rfrps-0.3.1-1.el9.x86_64.rpm
```

Install `rfrpc` and `rfrps` independently or on the same host. Installing a package leaves the service stopped and creates no credentials. Continue with [first startup](#first-startup).

### Build from source

Use the `v0.3.1` tag and its `Cargo.lock` for the [matching examples](examples/README.md). Record `git rev-parse HEAD` to match the source revision on both hosts.

Install Git, Rust with Cargo (tested with 1.97.1), a C/C++ toolchain, CMake and Perl. Debian 12 packages include `build-essential cmake perl pkg-config`. A normal build uses the checked-in dashboard bundle.

```sh
git clone --branch v0.3.1 --depth 1 https://github.com/HuChengSheng/rfrp.git
cd rfrp
git rev-parse HEAD
cargo build --locked --release --bin rfrps --bin rfrpc
./target/release/rfrps --version
./target/release/rfrpc --version
```

On Linux and macOS you can run the [TCP and UDP demo](examples/README.md#run-a-local-demo) from the repository root. It starts both endpoints and two local backends and verifies the returned bytes. The second command makes the current binaries available to the remaining examples in this shell.

```sh
python3 docs/examples/dual/demo.py --bin-dir target/release
export PATH="$PWD/target/release:$PATH"
```

On Windows use the `.exe` files under `target\release`. With GNU Make, `make release` builds the workspace binaries. Only after modifying the Vue console, run `make web` with Docker available, then rebuild the gateway. To export Linux binaries using Docker without a host Rust installation, run the following command from the repository root.

```sh
docker build --target binaries --output type=local,dest=./out .
./out/rfrps --version
```

Run the exported Linux programs on a matching Linux system. The [Docker deployment guide](docker.md) covers building and running the two images.

### Docker

```sh
docker pull huchengsheng/rfrps:0.3.1
docker pull huchengsheng/rfrpc:0.3.1
```

Use the [single-host Compose demo](docker.md#single-host-demo) for a test HTTP backend and automatic key generation. Use [separate gateway and client deployments](docker.md#two-hosts) for two machines.

## Signed Linux repositories

The [package site](https://huchengsheng.github.io/rfrp/) serves the latest stable release. Install curl, GnuPG and CA certificates first. Download the public key and compare its **full fingerprint** with `D6CD 8E87 06D0 6A86 A64C 725B D13C C525 645B 23AD`. Stop if they differ.

```sh
curl -fsSLo rfrp.asc https://huchengsheng.github.io/rfrp/rfrp.asc
gpg --show-keys --fingerprint rfrp.asc
```

### Debian 12 amd64

```sh
sudo install -D -m 0644 rfrp.asc /etc/apt/keyrings/rfrp.asc
echo 'deb [arch=amd64 signed-by=/etc/apt/keyrings/rfrp.asc] https://huchengsheng.github.io/rfrp/apt bookworm main' | sudo tee /etc/apt/sources.list.d/rfrp.list
sudo apt update
sudo apt install rfrpc
```

### Rocky Linux 9 x86_64

```sh
sudo install -D -m 0644 rfrp.asc /etc/pki/rpm-gpg/RPM-GPG-KEY-rfrp
sudo tee /etc/yum.repos.d/rfrp.repo >/dev/null <<'EOF'
[rfrp]
name=rfrp stable
baseurl=https://huchengsheng.github.io/rfrp/rpm/el9/x86_64/
enabled=1
includepkgs=rfrpc,rfrps
gpgcheck=1
repo_gpgcheck=1
gpgkey=file:///etc/pki/rpm-gpg/RPM-GPG-KEY-rfrp
EOF
sudo dnf install rfrpc
```

For the gateway, replace `rfrpc` with `rfrps`. DNF may ask to trust the key separately for packages and metadata. Check both prompts. APT authenticates the signed index and package hashes. DNF verifies the metadata and each RPM. The signed RPMs have different hashes from the original GitHub downloads.

Back up your configuration and keys before upgrading. For a client installed from these repositories, run `sudo apt update && sudo apt install --only-upgrade rfrpc` or `sudo dnf upgrade rfrpc`. Substitute `rfrps` for the gateway. Restart the program during a maintenance window and check its status.

## First startup

Use a separate, writable directory for each process. Keep the files there across restarts. Choose either the interactive setup below or the [commented configuration pair](configuration.md#run-the-sample-pair).

```sh
# Gateway host. The first run creates rfrps.toml and prints credentials on a terminal.
mkdir -m 700 gateway && cd gateway
rfrps
```

The gateway generates a **Connection Key** for tunnel clients and a separate **dashboard password**. If started without a terminal, collect them once from `.rfrps-bootstrap` in a private session and remove that temporary file after storing the credentials safely. Keep `rfrps.toml`. First startup with `rfrps --no-web` skips the dashboard.

Before giving out the key, review `proxy_bind` and `auth.allow_ports`. By default, mappings listen on all IPv4 interfaces. Use `allow_ports = ["6000"]` in the existing `[auth]` table to restrict registration to the example port. Verify and restart after editing. The application needs its own authentication.

For a named account with automatic TLS, first configure [a dedicated token on the gateway](configuration.md#tunnel-accounts). Run `rfrps usr office` to check the ports. On the client, use `rfrpc -s 192.168.1.3 --user office -m 6000:8080` in a new directory and enter only the office token. For global access, use the command below.

```sh
# Private host. Replace the gateway address and enter only the Connection Key.
mkdir -m 700 client && cd client
rfrpc -s 192.168.1.3 -m 6000:8080
```

A successful first registration writes `rfrpc.toml`. Run `rfrpc` in that directory on subsequent starts. If the target serves HTTP, request `http://192.168.1.3:6000/` from an allowed visitor host, using your own gateway address.

### Worker threads

`--workers` sets the worker count for `rfrpc` or `rfrps`. Most installations can omit it. To specify a count, add the flag to the startup command and restart that program.

```sh
rfrpc --workers 2 -c rfrpc.toml
rfrps --workers auto -c rfrps.toml
```

| Version | Default | Accepted values |
|---|---|---|
| v0.2.0 release | `1` | `1`–`64`, or `auto` to use the available CPU count up to 64. |
| v0.3.x | `auto` | Defaults to the available logical CPU count. A positive integer overrides it, up to twice that count. The program warns if it reduces the value or falls back to `1` when CPU detection fails. |

For native QUIC, keep `--workers auto` on both ends. On a gateway with multiple CPUs, `rfrps` uses one additional I/O thread to speed up uncompressed transfers for a single connected client. New transfers use the shared workers when compression is enabled or multiple clients are online. Set a numeric worker count to disable this automatic selection.

For `rfrpc`, automatic selection also depends on using one configuration with at least one published service and compression disabled on all services and visitors. Restart the client after changing compression settings to reapply automatic selection.

To limit concurrent compression and decompression jobs, see [`--codec-capacity`](configuration.md#codec-capacity).

## Map TCP ports

Choose one of these examples for a fresh directory. They publish the same port on both ends, change the gateway port, forward two services, or run a temporary mapping.

```sh
rfrpc -s 192.168.1.3 -l 8080
rfrpc -s 192.168.1.3 -r 6000 -l 8080
rfrpc -s 192.168.1.3:7443 -m 6000:8080 -m 6001:192.168.1.100:8081
rfrpc -s 192.168.1.3 -m 6000:8080 --no-save
```

| Flag | Meaning |
|---|---|
| `-s, --server` | Gateway host with an optional port. Enclose IPv6 addresses in brackets. |
| `-P, --server-port` | Alternative to including a port in the address. Defaults to 7443. |
| `-m, --map` | Repeatable `REMOTE:LOCAL` or `REMOTE:HOST:LOCAL`. Accepts a trailing `/tcp` or `/udp`. |
| `-l, --local-port` · `-r, --remote-port` · `-i, --local-ip` | Single mapping alternative to `-m`. Defaults to the same port and a local target of `127.0.0.1`. |
| `-n, --name` | Single mapping name. Defaults to `tcp-<remote port>` or `udp-<remote port>`. Automatic mappings use names such as `tcp-auto-8080`. |
| `--user` | Tunnel account for token enrollment. First use saves `auth.name`. Separate credentials require separate configurations. |
| `-p, --protocol` | TCP by default. Use `-p udp` for UDP. A per-mapping suffix takes precedence. |
| `--key-file` · `--key-stdin` | Use one for unattended enrollment. A file stores a path reference. Standard input supplies one key line. |
| `--save` · `--no-save` | Explicitly append to an existing TOML or keep this run temporary. |

A first successful connection saves the configuration unless you pass `--no-save`. With an existing file, shortcut mappings replace the active list for that run only. For example, stop the client and run `rfrpc -m 6001:8081 --save` to append a mapping to the original list. Edit the file to replace or remove an existing entry. A new gateway address requires new credentials.

A temporary mapping run skips `store_file` and disables local reload. Restart normally with `rfrpc -c rfrpc.toml` to use the saved mappings again. For a running instance use [Store commands](configuration.md#persistent-mappings) or [reload the file](#add-a-service-without-restarting).

### Request a free gateway port

Use `0` for the remote port only. The shorthand for a single TCP mapping is `-r 0 -l 8080`.

```sh
# Ask for independent TCP and UDP ports and keep the local targets fixed.
rfrpc -s 192.168.1.3 -m 0:8080 -m 0:5353/udp
# In a second terminal in the same directory, read the PORT column.
rfrpc st
```

The saved configuration keeps `":0"` so the client can request a port again. Check the result after reconnecting. For Docker, [limit the allocation range](configuration.md#automatic-port-assignment) to ports published on the host.

### Forward TCP and UDP together

In v0.3.x, native TCP and UDP mappings can share a port number. This example forwards both protocols on gateway port 6000 to port 5000 on the private host. Allow both TCP and UDP on the gateway. See the [Docker port example](docker.md#udp-mappings) for containers.

```sh
rfrpc -s 192.168.1.3 -m 6000:192.168.1.50:5000/tcp -m 6000:192.168.1.50:5000/udp
# Client, in a second terminal
rfrpc status -t udp -j
# Gateway
rfrps udp 6000 -j
```

## Check a running service

The gateway also accepts [SSH reverse forwarding](configuration.md#ssh-reverse-forwarding) from an OpenSSH client. After enabling the gateway listener, use `rfrps help ssh`, `rfrps ssh` and `rfrps ts -T ssh` to inspect authentication and sessions.

The [gateway console](http://127.0.0.1:7500/) uses the password generated during setup. The Connection Key is for the tunnel client. See [sign-in and session settings](configuration.md#dashboard-and-credentials).

![Gateway console sign-in page](assets/sign-in.png)

Run gateway commands on the gateway as the same OS user as the service. The local management channel works with the dashboard disabled.

```sh
rfrps status
rfrps get clients -o json
rfrps proxies -p 6000
rfrps conn -p 6000 -j
rfrps ev -j
rfrps info -j
rfrps help get connections
```

`rfrps conn` lists active connections. A short request may finish before you check. Use `rfrps ev` for recent registrations, removals and disconnects.

In native mode, `rfrps status -j` reports `data.native_traffic` since gateway startup. v0.3.0 counts closed streams. v0.3.1 also includes bytes already transferred on open connections. `sent_plain` counts application bytes sent to rfrpc and `received_plain` counts bytes received from rfrpc. If your script used to add live connection bytes to these totals, remove that step when upgrading to avoid double counting.

The gateway reports SSH separately in `data.ssh_traffic`. The monitoring page combines both application byte totals. Direct peer-to-peer traffic bypasses the gateway. For transfer rates, configure [Prometheus scraping](configuration.md#prometheus-metrics).

The console uses your browser language and falls back to English. Use the language menu in the upper right to change it.

| What to check | Where to look in the dashboard |
|---|---|
| Who publishes a port | Follow **Clients → Mappings → Connections**. |
| Recently closed connections | You can still view details for up to 15 minutes after a connection closes. The console retains the latest 1,024 entries. |
| Traffic when no connections are active | Open port traffic and filter by protocol and port. Totals include reuse of the same port since gateway startup. Direct traffic and services without a dedicated public port are excluded. |
| Data freshness | The dashboard and monitoring views refresh every five seconds while visible. Refresh other pages manually. |
| Available updates | Click the version to see stable releases in the same major series. Green means up to date, amber means an update is available and gray means the check was inconclusive. |

The current version is the running `rfrps` binary. While the console is visible, it checks for a new release every 15 minutes and retries after 5 minutes on failure. To check GitHub immediately, open the version menu and click the refresh icon next to **Latest**. This check does not install updates.

On v0.3.0 and v0.3.1, the gateway caches a successful check for 6 hours. Reload the console after that period to see new releases.

On the private host, run `rfrpc info -j` or `rfrpc status` from the client directory. Use `-c FILE` when you have a custom path. Run `rfrpc help map` to see the shortcut options.

Use `rfrpc st` to find the mapping name. The [manual example](examples/rfrpc.toml) uses `web`. The quick start generates `tcp-6000`. In the two commands below, replace `web` with your mapping name. The CLI accepts the global options before or after the status command.

```sh
rfrpc -c rfrpc.toml st -n web -j
rfrpc status --name web --mode=native --config=rfrpc.toml -j
```

If an edit made the file invalid, use `rfrpc --mode native -c rfrpc.toml info -j` to inspect the running instance by path. This requires its local management channel. Use `rfrpc verify -c rfrpc.toml` to locate errors in the edited file.

Run `rfrpc st -H` to check [gateway route health](configuration.md#check-route-health-from-a-client) or `rfrpc st web -H -j` for one service in JSON.

### Troubleshoot a dropped connection

Run `rfrpc st`, then check `services[].work` for the affected service in `rfrpc info -j`. If one connection fails, first check whether the client is still online.

| Counter | Meaning and next step |
|---|---|
| `completed` | Normal completion. For HTTP, check the application's response code or access log to confirm success. |
| `reset` | The visitor or backend reset the connection. Check both applications for early disconnects. v0.3.x also shows a `RESET` column in `rfrpc st`. |
| `policy_closed` | Access or service settings changed. Review recent reloads and port permissions. |
| `failed` | Forwarding failed or timed out. If `backend_errors` also increased, check that the private host can reach `target`. |

With logging enabled, match `flow_id` across the gateway and client logs. The `reset` counter requires v0.3.0 or later on both ends, including the access client and provider for PTCP. v0.2.0 omits this counter.

### Check connection and compression settings

Use `rfrps ts` to check TLS and [TCP multiplexing](configuration.md#tcp-multiplexing) for each client. In v0.3.x, `WORK=mixed` means the client uses both multiplexed and dedicated connections. Compare `multiplex` on each service in `rfrpc info -j` with live connections in `rfrps conn -j`.

For [native compression](configuration.md#compression), compare a client's mappings with its live connections. Replace `studio` with the client ID.

```sh
rfrps client studio --comp
rfrps proxy --client studio --comp -j
rfrps conn --comp -j
```

The first two commands show each mapping's current `compression` setting. A true `compression_enabled` means compression is allowed. Existing connections can retain an earlier setting after reload. Check them with `rfrps conn --comp`. For private connections, check `private_path`, then compare `access_compression` and `provider_compression`.

To reach a gateway through a restricted network, see [WebSocket and WSS](configuration.md#websocket-and-wss) and [custom DNS and environment proxies](configuration.md#custom-dns-and-environment-proxies). Check the actual session with `rfrps ts -T wss` or `rfrps ts -T websocket`. On the client, `rfrpc info -j` shows `custom_dns`, `proxy_source`, `proxy_hops`, `source_ip` and `dial_timeout_ms`. A null source IP lets the OS pick the address. Restart after changing the route. To return to direct TCP, disable `transport.proxy_from_env`, remove the proxy tables and WebSocket path, set `protocol = "tcp"` on both peers and restart them.

### Read-only gateway API

On a native gateway with [web management enabled](configuration.md#dashboard-and-credentials), the following requests use HTTP Basic authentication on loopback. Each command prompts for the dashboard password. Change `admin` if you chose another username. For a remote listener use its HTTPS URL and a trusted certificate.

```sh
base=http://127.0.0.1:7500/api/rfrp/v1
curl -fsS -u admin "$base/clients"
curl -fsS -u admin "$base/mappings?port=6000"
curl -fsS -u admin "$base/connections?port=6000"
curl -fsS -u admin "$base/events"
```

| Top-level field on `GET /api/rfrp/v1/clients` | Meaning |
|---|---|
| `native_sessions_used` | Active native sessions across the gateway, including sessions outside this page. |
| `native_session_limit` | Maximum native sessions on the gateway. |
| `service_limit` | Maximum registered services per native session. |

Read the records in `items`. For another page, pass the non-null `next_after` value as `?after=NUMBER`. The three quota fields belong to the v1 client list. Older responses may omit them. A missing field gives no information about the limit. The v2 live API uses separate cursors. With the dashboard disabled, inspect quotas locally with `rfrps quota -j`.

## Inspect gateway activity

Use these commands with a native gateway. Replace `office` with a named account or omit `-u` to inspect all sessions.

```sh
rfrps hb
rfrps pool -w
rfrps quota
rfrps hb -u office -j
rfrps help get heartbeats
```

| Command | How to read the result |
|---|---|
| `rfrps hb` | Check heartbeat counts and the time since the last reply. If replies stop, check whether the client is online. The remaining timeout does not measure network latency. |
| `rfrps pool -w` | Check pending, successful, failed, timed-out and cancelled requests. If waits or timeouts keep increasing, run `rfrps pool -d` to check [spare connections](configuration.md#work-connections). |
| `rfrps quota` | Check native session usage and the gateway limit, then registered, active and suspended mappings and active connections per client. Suspended mappings still count toward registration limits. SSH sessions do not consume native session slots. |

Per-session counters reset on reconnect. For continuous collection, enable the [separate Prometheus endpoint](configuration.md#prometheus-metrics).

## Drain and stop a client

Use native builds that support draining on both peers. Run the commands as the same OS user and with the same configuration path as the client. The default `local_status` setting enables local management. You can leave `local_reload` off.

For planned maintenance, run `rfrpc stop --grace 30s` to stop accepting connections and wait up to 30 seconds before exiting. Omit `--grace` to stop immediately. To inspect the remaining streams before scheduling exit, use the commands separately.

```sh
rfrpc drain -c rfrpc.toml
rfrpc info -c rfrpc.toml -j
rfrpc stop -c rfrpc.toml --grace 30s
```

- `drain` withdraws this client's mappings and closes its local access listeners. Shared gateway listeners continue serving other members. Existing streams can finish, including relayed and direct PTCP. UDP, PUDP, VNET and idle standby connections do not extend the wait.
- In `info -j`, check `phase` for `draining`, `drained` or `drain_failed`. The `drain_streams` count tracks streams still running on the client. Draining disables reconnects, new reloads and Store writes. Local status and stop remain available. Stop the process and start it again to resume service.
- `stop -j` returns an `outcome` of `stopped` for immediate stop, `drained` for successful completion, `timed_out` for forced closure at the deadline or `disconnected` if the gateway disconnected early. An explicit `--api-timeout` limits how long the command waits. An accepted stop continues if the caller times out.
- In directory mode, `-c` selects one instance. On SIGTERM or Ctrl+C all native instances share a five-second grace period. A second signal forces exit. Signals also work with `local_status` disabled. Check the restart policy and shutdown timeout of your container or service manager.
- If a startup credential command is blocked, send SIGTERM or Ctrl+C to the client process. The client cancels the helper and cleans up its child processes. During directory startup, other instances can register independently.

## Add a service without restarting

To add a mapping without editing TOML, use [Store](configuration.md#persistent-mappings) if the client has a writable `store_file`. The [local demo](examples/README.md#run-a-local-demo) adds and removes TCP 6001 this way. For a file-managed service, use the steps below.

For a client created by the quick start, append the following table to `rfrpc.toml`. Make sure port 6001 is allowed and your second app is listening on 8081.

```toml
[[services]]
name = "docs"
type = "tcp"
listen = ":6001"
target = "127.0.0.1:8081"
```

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload -c rfrpc.toml --dry-run -j
# Review the changed services and substitute the returned preview_id.
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
rfrpc status
```

If you use a hand-written configuration, enable `local_status`, `local_reload` and `dynamic_services` at startup. Use a restart when changing endpoint credentials or the gateway address. For a failed edit, restore the last working configuration and check the running mappings before retrying.

## Run as a Linux service

The DEB and RPM packages install binaries under `/usr/bin`. For a persistent service, use this [systemd template](examples/rfrp@.service) on a systemd host. For an archive installation, adjust `ExecStart` to the actual path. Run the [first startup](#first-startup) interactively before switching to systemd. Stop that foreground process first.

Run the following from the directory containing the working TOML. The example assumes a new system user and **the automatically generated inline key**. For files such as `connection.key`, PEM files or plugin data, also deploy each referenced file with the required permissions. Use `role=rfrpc` on the private host.

```sh
role=rfrps
sudo useradd --system --user-group --home-dir "/var/lib/$role" --shell /usr/sbin/nologin "$role"
sudo install -d -o "$role" -g "$role" -m 0700 "/var/lib/$role"
sudo install -o "$role" -g "$role" -m 0600 "$role.toml" "/var/lib/$role/$role.toml"
curl -fsSLo rfrp@.service https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/rfrp@.service
# Review the unit and adjust the binary path before installing.
sudo install -m 0644 rfrp@.service /etc/systemd/system/rfrp@.service
sudo -u "$role" "/usr/bin/$role" verify -c "/var/lib/$role/$role.toml"
sudo systemctl daemon-reload
sudo systemctl enable --now "rfrp@$role.service"
sudo journalctl -u "rfrp@$role.service" -n 50 --no-pager
```

Run the corresponding query on each host. For the client, use the same config path as the running service.

```sh
sudo -u rfrps /usr/bin/rfrps status
sudo -u rfrpc /usr/bin/rfrpc status -c /var/lib/rfrpc/rfrpc.toml
```

## Offline backup on Linux

Stop the instance before copying its files. Save the full configuration directory, including fragments, keys, certificates and any Store file. Keep the matching binaries or image digests for rollback. If you use [Docker](docker.md#back-up-mounted-data), include the persistent volumes.

**These copies contain credentials and are not encrypted.** Use a private directory on encrypted storage. Keep the snapshot outside the source tree and any web root. The following Linux example uses `gateway/rfrps.toml` from [first startup](#first-startup). Run it from a trusted directory.

```sh
# Run as the service user from the parent directory of gateway/.
(
  set -eu
  umask 077
  snapshot=$(mktemp -d ./rfrp-snapshot.XXXXXXXX)
  cp -a gateway "$snapshot/gateway"
  diff -qr --no-dereference gateway "$snapshot/gateway"
  printf 'Snapshot saved in %s\n' "$snapshot"
)
```

Restore into a new directory first. Supply any external files and environment variables before verifying.

```sh
# Replace the example name with the directory printed above.
(
  set -eu
  snapshot=./rfrp-snapshot.XXXXXXXX
  test -d "$snapshot/gateway"
  restore=$(mktemp -d ./rfrp-restore.XXXXXXXX)
  cp -a "$snapshot/gateway" "$restore/gateway"
  diff -qr --no-dereference "$snapshot/gateway" "$restore/gateway"
  rfrps verify -c "$restore/gateway/rfrps.toml"
  printf 'Verified copy in %s/gateway\n' "$restore"
)
```

- For a client, replace `gateway` with `client` in both commands and check the result with `rfrpc verify -c "$restore/client/rfrpc.toml"`. For raw frp files, use `--mode frp` and the corresponding filename.
- Keep relative paths intact. Back up files outside the directory separately, including absolute key paths saved by `--key-file`, SSH keys, external Store files and symlink targets. Recreate environment variables and credential commands on the new host.
- Check ownership and permissions as the service user. Review the restored grants and revoked credentials. Point the service at the verified copy, start it and check a real request. Keep the original directory until the check succeeds.

**Existing encrypted archives.** The v0.2.0 packages and images no longer ship the standalone backup utility. Keep the original executable and its separate key. Restore those archives into a new directory and verify the recovered files before upgrading.

## Upgrade and rollback

**Native mode.** v0.3.1 cannot connect to native v0.2.0 or v0.1.1 peers. Back up configurations, credentials and Store data, drain traffic, then upgrade the gateway, clients, visitors and embedded applications together.

**Rolling back to v0.2.0.** Restore the configuration backup for that release if possible. If you keep newer settings, remove `multiplex` from each `[[services]]` entry, remove `transport.pool_count` if set to `"auto"`, and drop `--codec-capacity` from startup commands. To enable multiplexing, set `multiplex = true` under `[transport]` in the client file.

**frp deployments.** You can replace one endpoint at a time in `--mode frp`. Keep the existing frp configuration format. For OIDC, remove `auth.oidc.insecureSkipVerify = true` and [configure the identity provider's trusted CA](frp-settings.md#oidc) when needed. Check the [security policy](../SECURITY.md) for supported versions.

**Compression when upgrading from v0.1.1.** Remove `transport.compression` from the gateway. Remove `dynamic_compression` and `services.compressible` from client configurations that contain them. The client default is now `auto`. To keep a service uncompressed, set `compression = "off"` in that service. If your Store contains this field, back it up and remove `compressible` from service entries in a private offline copy. Verify the client configuration against that copy before switching. Review [compression modes and inheritance](configuration.md#compression).

1. [Back up configuration and credentials](#offline-backup-on-linux), including the Store file. Keep issuer private keys offline. Drain traffic and stop the programs you plan to replace.
2. Use the new binaries to run `rfrps verify -c rfrps.toml` and `rfrpc verify -c rfrpc.toml`. For frp files, pass `--mode frp` and the actual filenames.
3. Start the gateway, then the clients. For systemd, run `sudo systemctl restart rfrp@rfrps.service` followed by `sudo systemctl restart rfrp@rfrpc.service`. See [Docker operations](docker.md#operations) for containers.
4. Check registrations with `rfrpc st` and send a real request. To roll back, stop both ends, restore matching binaries and configuration, then start in the same order.

## Troubleshooting

**Check the configuration**  Run `rfrps verify -c rfrps.toml` or `rfrpc verify -c rfrpc.toml` in the service's working directory and environment. Native diagnostics identify the field and, when available, the line and column in TOML, YAML and JSON. `services[1]` means the second mapping. In a reload response, `includes[0]` means the first fragment. A missing field may point to its parent section. Verify again after correcting the file. Offline checks cannot confirm reachability or port availability.

**Reload failed**  Read `Field`, `Reason` and `Action` to identify the setting and what to do next. See [which changes require a restart](configuration.md#reload). If the request timed out, check the running state before retrying.

**Connection failed**  With local status enabled on the native client, run `rfrpc info -c rfrpc.toml -j`. Read `last_failure.code` and `last_failure.hint`. Proxy failures may include a zero-based `proxy_hop` and a response code in `status`. For example, if `proxy_hop = 0` and `status = 407`, check the first proxy's credentials. Identical failures during continuous retries produce at most one warning every 30 seconds. A successful login clears `last_failure`.

An expired session brings back the sign-in form. A 403 indicates insufficient access. For a 404, check whether the resource still exists or return to the dashboard. If the loaded console shows 503, check the gateway and network and retry. When the server is fully offline, a fresh browser tab may show its own network error.

| Symptom | First check |
|---|---|
| Client cannot connect | Check the gateway address and protocol on both peers. The default uses TCP 7443. [QUIC](configuration.md#quic) uses UDP 7443. An official frp peer requires `--mode frp`. |
| Authentication fails | Check `auth.name` and the matching credentials. Omitting the name requests global access. A named login checks only the selected account. For file-based TLS, check the clock, server name and CA. |
| Port registration fails | Run `rfrps usr office` to view the account's effective ports. Check the global limit in `auth.allow_ports`, the control and dashboard ports, and existing listeners. |
| Mapping exists but requests fail | Test the target from the client’s network namespace. Verify application authentication and the protocol used by the caller. |
| HTTP works but UDP times out | Verify UDP publication separately. Run `rfrps udp 6000 -j` and compare the packet size and drop counters. Check [IPv6 datagram limits in frp mode](frp.md#ipv6-and-udp) when applicable. |
| Two clients conflict | Give each a different `client_id` and a separate gateway port. |
| Configuration is ambiguous | Choose the intended file with `-c`. Run `verify` before restarting. |
| Lost dashboard password | Run `rfrps admin reset` in the gateway directory and restart. See [credential handling](configuration.md#dashboard-and-credentials). |

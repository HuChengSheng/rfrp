# Install and run rfrp

[Overview](../README.md) · [简体中文](usage_zh.md) · [Configuration](configuration.md) · [Docker](docker.md) · [frp mode](frp.md)

## Installation

Install **`rfrps` on the gateway** and **`rfrpc` on the private host**. Visitors connect to the gateway using an ordinary application client, such as a browser. The private host initiates the tunnel, so it needs outbound connectivity to the gateway on TCP 7443 by default. Publish only the ports that visitors should reach.

| Deployment | Start here |
|---|---|
| Linux, Windows, macOS, BSD or Android | [v0.1.1 archives](https://github.com/HuChengSheng/rfrp/releases/tag/v0.1.1) · [All releases](https://github.com/HuChengSheng/rfrp/releases) |
| Debian 12 or Rocky Linux 9, x86_64 | [Signed APT and DNF repositories](#signed-linux-repositories) or [individual packages](#deb-and-rpm) |
| Containers | [Docker Hub, GHCR and Compose](docker.md) |
| Custom builds | [Build from source](#build-from-source) |

### Choose an archive

The examples pin **v0.1.1**. Use `uname -s` and `uname -m` on Unix. Choose `amd64` for `x86_64` and `arm64` for `aarch64` or Apple Silicon. Windows archives use ZIP. Other platforms use tar.gz. Each contains both programs. Linux archives also include `rfrp-backup`.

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
  version=0.1.1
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
$base = "https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1"
$dir = "rfrp_0.1.1_windows_amd64"
Invoke-WebRequest "$base/$dir.zip" -OutFile "$dir.zip"
Invoke-WebRequest "$base/rfrp_sha256_checksums.txt" -OutFile "checksums.txt"
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath "$dir.zip").Hash.ToLowerInvariant()
if (-not ([IO.File]::ReadAllLines("$PWD/checksums.txt") -contains "$hash  $dir.zip")) { throw "SHA-256 mismatch" }
Expand-Archive -LiteralPath "$dir.zip" -DestinationPath .
Set-Location -LiteralPath $dir
.\rfrpc.exe --version
```

### DEB and RPM

Choose a single package for each role. The following files are for **x86_64**. Check the [SHA-256 list](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrp_sha256_checksums.txt) before installing. To use repository signature checks and normal package upgrades, [configure the software source](#signed-linux-repositories).

| Platform | Client | Gateway |
|---|---|---|
| Debian 12 | [rfrpc.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrpc_0.1.1-1_amd64.deb) | [rfrps.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrps_0.1.1-1_amd64.deb) |
| Rocky Linux 9 | [rfrpc.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrpc-0.1.1-1.el9.x86_64.rpm) | [rfrps.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrps-0.1.1-1.el9.x86_64.rpm) |

```sh
# Debian 12. Choose the role for this host.
sudo apt install ./rfrpc_0.1.1-1_amd64.deb
sudo apt install ./rfrps_0.1.1-1_amd64.deb

# Rocky Linux 9. Choose the role for this host.
sudo dnf install ./rfrpc-0.1.1-1.el9.x86_64.rpm
sudo dnf install ./rfrps-0.1.1-1.el9.x86_64.rpm
```

Each package includes `rfrp-backup`. The two roles can coexist. Installing a package leaves the service stopped and creates no credentials. Continue with [first startup](#first-startup).

### Build from source

For a reproducible starting point use the release tag and `Cargo.lock`. Install Git, Rust with Cargo (tested with 1.97.1), a C/C++ toolchain, CMake and Perl. On Debian 12 the native tools include `build-essential cmake perl pkg-config`. A normal build uses the checked-in dashboard bundle.

```sh
git clone --branch v0.1.1 --depth 1 https://github.com/HuChengSheng/rfrp.git
cd rfrp
cargo build --locked --release --bin rfrps --bin rfrpc
./target/release/rfrps --version
./target/release/rfrpc --version
# Linux only, if you need the offline backup tool
cargo build --locked --release --bin rfrp-backup
```

On Windows use the `.exe` files under `target\release`. With GNU Make, `make release` builds the workspace binaries. Only after modifying the Vue console, run `make web` with Docker available, then rebuild the gateway. To export Linux binaries using Docker without a host Rust installation, run the following command from the repository root.

```sh
docker build --target binaries --output type=local,dest=./out .
./out/rfrps --version
```

Run the exported Linux programs on a matching Linux system. The [Docker deployment guide](docker.md) covers building and running the two images.

### Docker

```sh
docker pull huchengsheng/rfrps:0.1.1
docker pull huchengsheng/rfrpc:0.1.1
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

**Named accounts in source builds**  To restrict ports per client, use [named accounts](configuration.md#tunnel-accounts). For automatic TLS, connect with `rfrpc -s 192.168.1.3 --user office -m 6000:8080` and enter the office token. Use `rfrps usr office` to check allowed ports. Give that client only the office token.

```sh
# Private host. Replace the gateway address and enter only the Connection Key.
mkdir -m 700 client && cd client
rfrpc -s 192.168.1.3 -m 6000:8080
```

A successful first registration writes `rfrpc.toml`. Run `rfrpc` in that directory on subsequent starts. If the target serves HTTP, request `http://192.168.1.3:6000/` from an allowed visitor host, using your own gateway address. The CLI option `--workers` accepts `1`–`64` or `auto`, defaults to one, and belongs before the startup arguments, e.g. `rfrpc --workers 2 -c rfrpc.toml`.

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
| `-p, --protocol` | TCP by default. With current source builds on both peers, use `-p udp` for UDP. A per-mapping suffix takes precedence. |
| `--key-file` · `--key-stdin` | Use one for unattended enrollment. A file stores a path reference. Standard input supplies one key line. |
| `--save` · `--no-save` | Explicitly append to an existing TOML or keep this run temporary. |

A first successful connection saves the configuration unless you pass `--no-save`. With an existing file, shortcut mappings replace the active list for that run only. For example, stop the client and run `rfrpc -m 6001:8081 --save` to append a mapping to the original list. Edit the file to replace or remove an existing entry. A new gateway address requires new credentials.

### Request a free gateway port

Build both peers from current source. Use `0` for the remote port only. The shorthand for a single TCP mapping is `-r 0 -l 8080`.

```sh
# Ask for independent TCP and UDP ports and keep the local targets fixed.
rfrpc -s 192.168.1.3 -m 0:8080 -m 0:5353/udp
# In a second terminal in the same directory, read the PORT column.
rfrpc st
```

The saved configuration keeps `":0"` so the client can request a port again. Check the result after reconnecting. For Docker, [limit the allocation range](configuration.md#automatic-port-assignment) to ports published on the host.

### Forward TCP and UDP together

Build both endpoints from the current source. Use [frp mode](frp.md) for UDP on v0.1.1. This example forwards both protocols on gateway port 6000 to port 5000 on the private host.

```sh
rfrpc -s 192.168.1.3 -m 6000:192.168.1.50:5000/tcp -m 6000:192.168.1.50:5000/udp
rfrpc status -t udp -j
```

## Check a running service

Current source builds also accept [SSH reverse forwarding](configuration.md#ssh-reverse-forwarding) from an OpenSSH client. After enabling the gateway listener, use `rfrps help ssh`, `rfrps ssh` and `rfrps ts -T ssh` to inspect authentication and sessions.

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

`rfrps conn` lists active connections. A short HTTP request may have ended by the time you inspect the table. Use `rfrps ev` for recent registration and disconnect events. The dashboard opens on the overview and follows the browser language with English as fallback. Select **Clients → Mappings → Connections** to follow a live service.

On the private host, run `rfrpc info -j` or `rfrpc status` from the client directory. Use `-c FILE` when you have a custom path. Run `rfrpc help map` to see the shortcut options.

With both peers built from current source, run `rfrpc st -H` to check [gateway route health](configuration.md#check-route-health-from-a-client) or `rfrpc st web -H -j` for one service in JSON.

On current source builds, use `rfrps ts` to check TLS and [TCP multiplexing](configuration.md#tcp-multiplexing) per client. Use `rfrps ts -j` for JSON and `rfrps help ts` for filters.

For [native compression](configuration.md#compression) on current builds, compare a client's mappings with its live connections. Replace `studio` with the client ID.

```sh
rfrps client studio --comp
rfrps proxy --client studio --comp -j
rfrps conn --comp -j
```

The first two queries show the current policy for each mapping. In JSON, `data.items[].compression` is `auto`, `on` or `off`. A true `compression_enabled` means a frame may be compressed. Check `rfrps conn --comp` for the policy in effect when a connection opened. Streams can outlive a client reload. For private connections, compare `private_path`, `access_compression` and `provider_compression`. A direct connection uses the access policy. Relayed traffic follows each client's policy on its own link.

To reach a gateway through a restricted network, see [WebSocket and WSS](configuration.md#websocket-and-wss) and [custom DNS and environment proxies](configuration.md#custom-dns-and-environment-proxies). Check the actual session with `rfrps ts -T wss` or `rfrps ts -T websocket`. On the client, `rfrpc info -j` shows `custom_dns`, `proxy_source`, `proxy_hops`, `source_ip` and `dial_timeout_ms`. A null source IP lets the OS pick the address. Restart after changing the route. To return to direct TCP, disable `transport.proxy_from_env`, remove the proxy tables and WebSocket path, set `protocol = "tcp"` on both peers and restart them.

## Inspect gateway activity

Use these commands with a native gateway built from current source. Replace `office` with a named account or omit `-u` to inspect all sessions.

```sh
rfrps hb
rfrps pool -w
rfrps quota
rfrps hb -u office -j
rfrps help get heartbeats
```

| Command | How to read the result |
|---|---|
| `rfrps hb` | Check Ping and Pong counts, the ages of the latest Pong and control message, and the remaining read timeout per session. Any complete control message ends the current read. The remaining time does not measure latency. |
| `rfrps pool -w` | Inspect on-demand requests waiting, served, rejected by the backend, timed out or cancelled. Warm pool hits bypass this queue. Use `rfrps pool -d` for target and idle counts. |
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

## Add a service without restarting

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
rfrpc reload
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
curl -fsSLo rfrp@.service https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/examples/rfrp@.service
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

### Upgrade and rollback

**Upgrading from v0.1.1.** You can keep using v0.1.1 in frp compatibility mode (`--mode frp`). Native mode has changed substantially and is incompatible with v0.1.1. Stop all v0.1.1 native clients before upgrading the gateway. Upgrade both ends in one maintenance window. For rollback, restore both ends and their matching configurations together.

**Native compression changes.** Remove `transport.compression` from the gateway. Remove `dynamic_compression` and `services.compressible` from client configurations that contain them. The client default is now `auto`. To keep a service uncompressed, set `compression = "off"` in that service. If using a Store from an earlier development build, back it up and remove `compressible` from service entries in a private offline copy. Verify the client configuration against that copy before switching. Review [compression modes and inheritance](configuration.md#compression).

Back up both configurations, referenced secrets, certificates, plugin data and the previous binaries. On Linux, the current source version of `rfrp-backup` supports automatic TLS and native accounts. It includes relative token files, OIDC credentials and account certificates within the configuration directory. The archive allows up to 2048 files including the configuration and 16 MiB of encoded payload. Keep issuer private keys offline. Prepare external commands, environment variables, absolute paths, SSH keys and Store data separately. The v0.1.1 native backup reader expects a full mTLS file set or explicit plaintext SCRAM. Protect backups like the originals.

Update the gateway first, then the clients. Verify the files, restart the matching unit with `sudo systemctl restart rfrp@rfrps.service` or `sudo systemctl restart rfrp@rfrpc.service` and check a real request. To roll back, stop the affected process, restore the matching binaries and configuration, verify and restart. For Docker use [the container procedure](docker.md#operations).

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
| Two clients conflict | Give each a different `client_id` and a separate gateway port. |
| Configuration is ambiguous | Choose the intended file with `-c`. Run `verify` before restarting. |
| Lost dashboard password | Run `rfrps admin reset` in the gateway directory and restart. See [credential handling](configuration.md#dashboard-and-credentials). |

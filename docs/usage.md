# Installing and using rfrp

[Overview](../README.md) · [简体中文](usage_zh.md) · [Configuration](configuration.md) · [Docker](docker.md) · [frp compatibility](frp.md) · [Examples](examples/README.md)

[Install](#installation) · [First startup](#first-startup) · [CLI port mapping](#map-tcp-ports) · [Check status](#check-a-running-service) · [Live reload](#add-a-service-without-restarting) · [systemd](#run-as-a-linux-service) · [Upgrade & rollback](#upgrade-and-rollback) · [Troubleshooting](#troubleshooting)

## Installation

Install **`rfrps`** on your public server (gateway) and **`rfrpc`** on your private machine. By default, the gateway accepts client tunnels on TCP `7443` and exposes only the service ports you map (such as `6000`).

| Environment | Recommended method |
|---|---|
| Linux, Windows, macOS, BSD, Android | Download a [v0.3.1 prebuilt archive](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1) |
| Debian 12 or Rocky Linux 9 (`x86_64`) | Install [DEB / RPM packages](#deb-and-rpm) or use [signed APT / DNF repositories](#signed-linux-repositories) |
| Containers | Pull [Docker / Compose images](docker.md) |
| Source build | [Build from source](#build-from-source) |

### Check the installed version

```sh
rfrps --version   # rfrps 0.3.1 (frp compatibility 0.72.0)
rfrpc --version   # rfrpc 0.3.1 (frp v0.72.0)
```

> In native mode, run **0.3.1** on both ends. To interoperate with official `frps` / `frpc`, see [frp compatibility mode](frp.md).

### Choose an archive

Every release archive includes both `rfrps` and `rfrpc`. Pick `amd64` for `x86_64` and `arm64` for `aarch64` / Apple Silicon.

| OS | Architecture suffixes |
|---|---|
| Linux (`tar.gz`) | `amd64`, `arm64`, `arm` (ARMv5TE), `arm_hf` (ARMv7), `riscv64`, `loong64`, `mips_hf`, `mipsle_hf`, `mips64`, `mips64le` |
| Windows (`zip`) | `amd64`, `arm64` |
| macOS (`darwin`, `tar.gz`) | `arm64`, `amd64` |
| FreeBSD / OpenBSD (`tar.gz`) | `amd64`, `arm64` |
| Android 9+ (`tar.gz`) | `arm64` (CLI binary) |

**Linux / macOS**

Run in an empty directory. The script selects the package for these systems. For other Linux architectures, use the suffix from the table above. Set `role=rfrpc` on the private host or `role=rfrps` on the gateway.

| OS | Intel / AMD x86_64 | ARM64 |
|---|---|---|
| Linux | `linux_amd64` | `linux_arm64` |
| macOS | `darwin_amd64` | `darwin_arm64` (Apple Silicon) |

```sh
(
  set -eu
  role=rfrpc
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) platform=linux_amd64 ;;
    Linux-aarch64|Linux-arm64) platform=linux_arm64 ;;
    Darwin-x86_64) platform=darwin_amd64 ;;
    Darwin-arm64) platform=darwin_arm64 ;;
    *) echo "Choose the archive for your platform manually" >&2; exit 1 ;;
  esac
  dir="rfrp_0.3.1_$platform"
  file="$dir.tar.gz"
  base=https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1
  curl -fsSLo "$file" "$base/$file"
  curl -fsSLo sums.txt "$base/rfrp_sha256_checksums.txt"
  awk -v f="$file" '$2 == f {print; n++} END {if (n != 1) exit 1}' sums.txt > selected.sha256
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c selected.sha256
  else
    shasum -a 256 -c selected.sha256
  fi
  tar -xzf "$file"
  sudo mkdir -p /usr/local/bin
  sudo install -m 0755 "$dir/$role" "/usr/local/bin/$role"
)
```

**Windows PowerShell**

Use a new directory. Set `$arch` to `arm64` for Windows on ARM and `$role` to `rfrps` for the gateway. The script checks SHA-256 before extracting or running the program.

```powershell
$arch = "amd64"
$role = "rfrpc"
$base = "https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1"
$dir = "rfrp_0.3.1_windows_$arch"
$file = "$dir.zip"
Invoke-WebRequest "$base/$file" -OutFile $file -ErrorAction Stop
Invoke-WebRequest "$base/rfrp_sha256_checksums.txt" -OutFile "sums.txt" -ErrorAction Stop
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file -ErrorAction Stop).Hash
$lines = [System.IO.File]::ReadAllLines((Resolve-Path -LiteralPath "sums.txt").Path)
if ($lines -notcontains "$hash  $file") { throw "SHA-256 verification failed for $file" }
Expand-Archive -LiteralPath $file -DestinationPath . -ErrorAction Stop
& ".\$dir\$role.exe" --version
```

### DEB and RPM

Install only the package needed for each `x86_64` host:

| Distribution | Client | Gateway |
|---|---|---|
| Debian 12 | [`rfrpc_0.3.1-1_amd64.deb`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc_0.3.1-1_amd64.deb) | [`rfrps_0.3.1-1_amd64.deb`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps_0.3.1-1_amd64.deb) |
| Rocky Linux 9 | [`rfrpc-0.3.1-1.el9.x86_64.rpm`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc-0.3.1-1.el9.x86_64.rpm) | [`rfrps-0.3.1-1.el9.x86_64.rpm`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps-0.3.1-1.el9.x86_64.rpm) |

```sh
# Debian 12 (replace rfrpc with rfrps on the gateway)
sudo apt install ./rfrpc_0.3.1-1_amd64.deb

# Rocky Linux 9 (replace rfrpc with rfrps on the gateway)
sudo dnf install ./rfrpc-0.3.1-1.el9.x86_64.rpm
```

### Build from source

Requires Git, Rust (1.97.1+), a C/C++ toolchain, CMake, and Perl:

```sh
git clone --branch v0.3.1 --depth 1 https://github.com/HuChengSheng/rfrp.git
cd rfrp
cargo build --locked --release --workspace --bins
./target/release/rfrps --version
```

If you edit the `web/` frontend, run `make web` before compiling `rfrps`. Without a local Rust toolchain, you can export Linux binaries via Docker: `docker build --target binaries --output type=local,dest=./out .`.

### Docker

```sh
docker pull huchengsheng/rfrps:0.3.1
docker pull huchengsheng/rfrpc:0.3.1
```

See the [Docker and Compose deployment guide](docker.md).

## Signed Linux repositories

The [signed package repository](https://huchengsheng.github.io/rfrp/) tracks the latest stable release. Download the public key and verify its full fingerprint `D6CD 8E87 06D0 6A86 A64C 725B D13C C525 645B 23AD`:

```sh
curl -fsSLo rfrp.asc https://huchengsheng.github.io/rfrp/rfrp.asc
gpg --show-keys --fingerprint rfrp.asc
```

### Debian 12 amd64

```sh
sudo install -D -m 0644 rfrp.asc /etc/apt/keyrings/rfrp.asc
echo 'deb [arch=amd64 signed-by=/etc/apt/keyrings/rfrp.asc] https://huchengsheng.github.io/rfrp/apt bookworm main' | sudo tee /etc/apt/sources.list.d/rfrp.list
sudo apt update && sudo apt install rfrpc   # Use rfrps on the gateway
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
sudo dnf install rfrpc   # Use rfrps on the gateway
```

## First startup

Run each binary in its own private working directory:

```sh
# 1. Gateway host: creates rfrps.toml and prints the Connection Key & dashboard password
mkdir -m 700 gateway && cd gateway || exit 1
rfrps
```

```sh
# 2. Private host: replace the gateway IP, paste the Connection Key, and rfrpc.toml is saved
mkdir -m 700 client && cd client || exit 1
rfrpc -s 203.0.113.10 -m 6000:8080
```

- In Docker or non-interactive runs, initial credentials are written to `.rfrps-bootstrap`; copy them securely and delete that temporary file. Pass `--no-web` on first run if you do not want the dashboard.
- Automatic setup listens on all IPv4 interfaces with a broad port range; for production, narrow `allow_ports = ["6000"]` under `[auth]` in `rfrps.toml`, validate with `rfrps verify -c rfrps.toml`, and restart.

### Worker threads

`--workers` defaults to `auto` (sized to available logical CPUs; most deployments need no tuning). Pass `--workers 2` to pin a thread count, or [`--codec-capacity`](configuration.md#codec-capacity) to cap concurrent compression tasks.

For native QUIC, keep `--workers auto` for automatic scheduling. With several CPUs, the standalone gateway uses an extra I/O thread for uncompressed transfers with one connected client. Compressed transfers and new transfers with multiple clients use shared workers. The standalone client selects a single thread for one native QUIC configuration with at least one published service and compression off for every service and access entry. Restart after changing compression to reapply this choice. An explicit worker count disables automatic selection.

## Map TCP ports

Choose one command below per run. The first successful registration saves `rfrpc.toml` unless you pass `--no-save`. With an existing TOML for the same gateway, shortcut mappings replace the saved list for this run only. Use `--save` to append and persist them. Edit the file to change credentials. Use a separate directory to switch accounts or gateways.

Use `--key-file` or `--key-stdin` for initial setup in a new directory. Omit both when reusing the same gateway configuration. Check port grants first. If `allow_ports` is restricted to `["6000"]`, grant `8080` or `6001` before using those examples.

```sh
# Gateway 8080 -> local 127.0.0.1:8080 (same port)
rfrpc -s 203.0.113.10 -l 8080
```

```sh
# Gateway 6000 -> local 8080, and gateway 6001 -> LAN host 192.168.1.100:8081
rfrpc -s 203.0.113.10 -m 6000:8080 -m 6001:192.168.1.100:8081
```

```sh
# Non-interactive startup reading the Connection Key from a file
rfrpc -s 203.0.113.10 --key-file connection.key -m 6000:8080
```

| Flag | Description |
|---|---|
| `-s, --server` / `-P, --server-port` | Gateway host (with optional port); control port defaults to `7443`. |
| `-m, --map` | `REMOTE:LOCAL` or `REMOTE:TARGET_IP:LOCAL`, with optional `/tcp` or `/udp` suffix (repeatable). |
| `-l` / `-r` / `-i` / `-n` | Single-service local port, remote port, local IP (default `127.0.0.1`), and service name. |
| `--user` | Authenticate as a [named tunnel account](configuration.md#tunnel-accounts). |
| `--key-file` / `--key-stdin` | Read the Connection Key from a file or stdin for unattended runs. |
| `--save` / `--no-save` | Append to an existing `rfrpc.toml`, or run temporarily without writing to disk. |

### Request a free gateway port

Set the remote port to `0` to request an available port within the grant. Leave the client running and run `rfrpc st` in another terminal in the same directory.

```sh
rfrpc -s 203.0.113.10 -m 0:8080 -m 0:5353/udp
```

```sh
# In another terminal in the same directory
rfrpc st
```

### Forward TCP and UDP together

TCP and UDP mappings can share the same gateway port number (open both protocols in your firewall or Docker ports):

```sh
rfrpc -s 203.0.113.10 -m 6000:192.168.1.50:5000/tcp -m 6000:192.168.1.50:5000/udp
```

## Check a running service

- **Web dashboard**: Open [http://127.0.0.1:7500/](http://127.0.0.1:7500/) on the gateway and sign in with the dashboard password (not the Connection Key; see [Dashboard and credentials](configuration.md#dashboard-and-credentials)). Use the language selector in the top-right corner. Inspect clients, mappings, active connections, and cumulative port traffic.

**Release checks.** The version in the sidebar identifies the running gateway. Green means it matches the latest stable release in its major series, amber means an update is available and gray means the check was inconclusive. **v0.3.0 and v0.3.1** cache a successful check for six hours. Reload the page after the gateway cache expires. **The main branch after v0.3.1** checks every 15 minutes while visible and retries after 5 minutes on failure. Open the version panel and click the refresh icon next to **Latest** to check immediately. This does not install an update.

![Gateway console sign-in page](assets/sign-in.png)

- **CLI inspection** (run as the same OS user that started the process; add `-j` for JSON):

```sh
# On the gateway
rfrps status              # Summary and cumulative traffic
rfrps clients             # Online client sessions
rfrps proxies -p 6000     # Mappings on port 6000
rfrps conn -p 6000        # Active connections (use `rfrps ev` for recent events)

# On the client
rfrpc st                  # Local mapping status (add -H to query gateway route health)
rfrpc info -j             # Detailed session, pool, and last_failure diagnostics
```

### Troubleshoot a dropped connection

Check `services[].work` in `rfrpc info -j`:

- `completed`: Closed cleanly.
- `reset`: Reset by the visitor or backend app (also shown in the `RESET` column of `rfrpc st`).
- `policy_closed`: Closed after a port permission or config reload.
- `failed`: Relay error or unreachable `target` (test reaching `target` directly from the client host).

### Check connection and compression settings

```sh
rfrps ts                  # Inspect transport protocol, TLS, and multiplexing per client
rfrps client --comp       # Inspect compression policy (auto / on / off) per mapping
```

### Read-only gateway API

When `[web]` is enabled, query read-only JSON endpoints with HTTP Basic authentication (paginate with `?after=<next_after>`):

```sh
base=http://127.0.0.1:7500/api/rfrp/v1
curl -fsS -u admin "$base/clients"
curl -fsS -u admin "$base/mappings?port=6000"
curl -fsS -u admin "$base/connections?port=6000"
```

## Inspect gateway activity

```sh
rfrps hb          # Client heartbeat timestamps
rfrps pool -w     # Work-connection pool waits and timeouts (use `rfrps pool -d` for idle counts)
rfrps quota       # Gateway session limits and per-client mapping/connection counts
```

## Drain and stop a client

Before maintenance, withdraw public listeners and let in-flight streams finish cleanly:

```sh
# Stop accepting new connections and wait up to 30 seconds before exiting
rfrpc stop -c rfrpc.toml --grace 30s
```

Or run `rfrpc drain -c rfrpc.toml` first and watch `drain_streams` reach `0` in `rfrpc info -c rfrpc.toml -j`.

## Add a service without restarting

Authorize the new port first. To keep 6000 and add 6001, set `allow_ports = ["6000-6001"]` under `[auth]` and check the named account’s own port list. Start the gateway or run `rfrps reload users`, then choose one method below.

1. **Reload `rfrpc.toml`** (requires `local_reload = true` and `dynamic_services = true`): append a new `[[services]]` block, preview, and apply:

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload -c rfrpc.toml --dry-run -j
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
```

2. **Use the CLI Store.** Keep `local_status` enabled and set `local_reload = true`, `dynamic_services = true` and `store_file = "routes.store"`. Ensure the directory is writable and restart the client when enabling Store or changing the path. In a second terminal in the client directory, run `rfrpc store add docs 6001:8081`. See [Persistent mappings](configuration.md#persistent-mappings).

## Run as a Linux service

Run from the directory containing the verified configuration. Stop any foreground instance first. For an existing service account, skip `useradd`. Set `role=rfrps` for a gateway or `role=rfrpc` for a client. DEB/RPM installations use `/usr/bin`. Change `bindir` to `/usr/local/bin` for an archive install there. Roles on the same host share the unit template and binary directory.

The example installs the main TOML and its `connection.key` if present. Skip the key copy for inline credentials. For named accounts, TLS, includes or Store, install the referenced files with their original relative paths before verification. Use service-owned directories with mode `0700` and private files with mode `0600`. Check access to absolute paths as well.

```sh
role=rfrps
bindir=/usr/bin
dest="/var/lib/$role"
sudo useradd --system --user-group --home-dir "$dest" --shell /usr/sbin/nologin "$role"
sudo install -d -o "$role" -g "$role" -m 0700 "$dest"
sudo install -o "$role" -g "$role" -m 0600 "$role.toml" "$dest/$role.toml"
if [ -f connection.key ]; then
  sudo install -o "$role" -g "$role" -m 0600 connection.key "$dest/connection.key"
fi
```

Install any additional files now. In the same shell, verify as the service user before enabling the unit.

```sh
(
  set -eu
  sudo -u "$role" "$bindir/$role" verify -c "$dest/$role.toml"
  curl -fsSLo rfrp@.service https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/rfrp@.service
  sed "s|^ExecStart=/usr/bin/|ExecStart=$bindir/|" rfrp@.service > rfrp@.local.service
  sudo install -m 0644 rfrp@.local.service /etc/systemd/system/rfrp@.service
  sudo systemctl daemon-reload
  sudo systemctl enable --now "rfrp@$role.service"
)
```

After the service starts, check the logs and status.

```sh
sudo journalctl -u "rfrp@$role.service" -n 50
if [ "$role" = rfrpc ]; then
  sudo -u "$role" "$bindir/$role" status -c "$dest/$role.toml"
else
  sudo -u "$role" "$bindir/$role" status
fi
```

## Offline backup on Linux

Stop the instance and copy the entire configuration directory (main TOML, `includes` fragments, key/certificate files, and `routes.store`) to a private backup location, then verify the copy:

```sh
umask 077
cp -a gateway gateway-backup-$(date +%Y%m%d)
rfrps verify -c gateway-backup-$(date +%Y%m%d)/rfrps.toml
```

For Docker deployments, back up bind-mounted directories and named volumes as well (see [Back up mounted data](docker.md#back-up-mounted-data)).

## Upgrade and rollback

- **Native mode (upgrade both ends together)**: **v0.3.1** is not wire-compatible with native v0.2.0 or v0.1.1. Back up your config directory and previous binaries, drain traffic, upgrade `rfrps` and all `rfrpc` clients together, and start the gateway before the clients.
- **frp compatibility mode (`--mode frp`)**: Endpoints can be upgraded one at a time while keeping existing `frps.toml` / `frpc.toml` files (if using OIDC, remove `auth.oidc.insecureSkipVerify = true`).
- **Rollback**: Stop both processes, restore the matching previous binaries and backed-up config directories, start the gateway then the clients, and confirm with `rfrpc st`.

## Troubleshooting

| Symptom | What to check first |
|---|---|
| Config validation error | Run `rfrps verify -c rfrps.toml` or `rfrpc verify -c rfrpc.toml` for exact field, line, and column diagnostics. |
| Client cannot connect | Check `last_failure` in `rfrpc info -j`. Verify firewall access to TCP `7443` (or UDP `7443` for QUIC); pass `--mode frp` when connecting to official `frps`. |
| Authentication failed | Ensure both ends share the same Connection Key; for named accounts, match `auth.name` on the client with `[auth.users.<name>]` on the gateway. |
| Port registration rejected | Check `auth.allow_ports` (and per-user `allow_ports`) on the gateway and confirm no other process is bound to the port. |
| Mapping is `running` but requests fail | Test `target` directly from the client host (e.g., `curl 127.0.0.1:8080`) and verify the gateway firewall allows the mapped port. |
| TCP works, UDP times out | Open the UDP port separately in your firewall and Docker (`-p 6000:6000/udp`); inspect `rfrps udp 6000 -j` for dropped packets. |
| Forgot the dashboard password | Run `rfrps admin reset -c rfrps.toml` for generated TOML with `web.password_hash`. Edit `web.password` directly if set manually. Restart the gateway in either case. See [non-interactive resets](configuration.md#dashboard-and-credentials). |

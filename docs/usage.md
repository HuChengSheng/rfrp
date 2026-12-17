# Using rfrp

[Overview](../README.md) · [简体中文](usage_zh.md) · [Native configuration](configuration.md) · [frp mode](frp.md)

## Installation

Install the client (`rfrpc`) on the private host and the gateway (`rfrps`) on the public host. Choose an archive for your OS and CPU from [GitHub Releases](https://github.com/HuChengSheng/rfrp/releases). Before extracting, compare its SHA-256 digest with the entry in that release's `rfrp_sha256_checksums.txt`. Linux users can also use the [signed repositories](#signed-linux-repositories).

| Operating system | Architecture suffixes |
|---|---|
| Linux | `amd64`, `arm64`, `arm`, `arm_hf`, `riscv64`, `loong64`, `mips_hf`, `mipsle_hf`, `mips64`, `mips64le` |
| Windows, macOS | `amd64`, `arm64` |
| FreeBSD, OpenBSD | `amd64`, `arm64` |
| Android 9 or later | `arm64` (command line) |

Check the available assets for each version. Linux requires glibc and libgcc. On 32-bit ARM, choose `arm` for soft float or `arm_hf` for hard float. The 32-bit MIPS builds require hard float. On x86_64, you can also download a DEB for Debian 12 or an RPM for Rocky Linux 9 and run `sudo apt install ./filename.deb` or `sudo dnf install ./filename.rpm`. Both roles include `rfrp-backup`.

### Build from source

From the repository root, use Cargo with a recent Rust toolchain and a C/C++ build toolchain for native dependencies. The Dockerfile pins the build image to Rust 1.97. The gateway embeds the built dashboard, so a normal backend build does not require Node.js.

```sh
cargo build --release --locked --bin rfrps --bin rfrpc
```

Find the two binaries in `target/release/`. Copy `rfrps` to the gateway, `rfrpc` to the private host, and add them to the respective command paths. On Windows the executables have an `.exe` suffix. Use separate private working directories for the runtime files. Follow the [quick start](../README.md#quick-start) or try the [loopback configuration](configuration.md#gateway).

### Docker

Pull the [gateway](https://hub.docker.com/r/huchengsheng/rfrps) and [client](https://hub.docker.com/r/huchengsheng/rfrpc) from Docker Hub. To pull the same images from GHCR, prefix each image name with `ghcr.io/`. Both images include `rfrp-backup` and support AMD64, ARM64, ARMv7 and RISC-V 64.

The server example publishes TCP 7443 for the tunnel and 6000 for the application. Limit host bindings and incoming traffic to the intended network before starting.

```sh
docker pull huchengsheng/rfrps:0.1.0
docker pull huchengsheng/rfrpc:0.1.0
docker run -d --name rfrps -v rfrps-config:/etc/rfrp \
  -p 7443:7443 -p 6000:6000 huchengsheng/rfrps:0.1.0
```

The images run as UID 65532 in `/etc/rfrp`. Use a persistent, writable volume per role. The first gateway process writes a private `.rfrps-bootstrap` file. From a trusted terminal, run `docker exec rfrps cat /etc/rfrp/.rfrps-bootstrap`. Keep it out of logs, store the credentials securely, then remove the bootstrap copy from the volume. Preserve `rfrps.toml` across restarts.

For a client in Docker, put a prepared [client configuration](configuration.md#client) and its private key file in a separate volume named `rfrpc-config`. Set `server` to an address reachable from the container. Set `target` to the service name on a shared Docker network, or another reachable host. Inside the container, `127.0.0.1` refers to that container. When using a named application network, pass `--network` with its name.

```sh
docker run -d --name rfrpc -v rfrpc-config:/etc/rfrp huchengsheng/rfrpc:0.1.0
```

Use `docker exec rfrps rfrps status` to check the gateway. The dashboard listens on container loopback by default. Publishing port 7500 alone will not expose it. For remote access configure [dashboard HTTPS](configuration.md#dashboard-and-credentials) first.

To build locally, run these commands at the repository root and use `rfrp-server` and `rfrp-client` in the examples above.

```sh
docker build --target server -t rfrp-server .
docker build --target client -t rfrp-client .
```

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
| `-m, --map` | Repeatable `REMOTE:LOCAL` or `REMOTE:HOST:LOCAL`. Accepts a trailing `/tcp`. |
| `-l, --local-port` · `-r, --remote-port` · `-i, --local-ip` | Single mapping alternative to `-m`. Defaults to the same port and a local target of `127.0.0.1`. |
| `-n, --name` | Name for a single mapping. Defaults to `tcp-<remote port>`. |
| `-p, --protocol` | Native quick mappings currently support TCP. Use [frp mode](frp.md) for UDP and other proxy types. |
| `--key-file` · `--key-stdin` | Use one for unattended enrollment. A file stores a path reference. Standard input supplies one key line. |
| `--save` · `--no-save` | Explicitly append to an existing TOML or keep this run temporary. |

A first successful connection saves the configuration unless you pass `--no-save`. With an existing file, shortcut mappings replace the active list for that run only. For example, stop the client and run `rfrpc -m 6001:8081 --save` to append a mapping to the original list. Edit the file to replace or remove an existing entry. A new gateway address requires new credentials.

## Check a running service

The [gateway console](http://127.0.0.1:7500/) uses the administrator password from setup. The Connection Key is for the tunnel client. See [sign-in and session settings](configuration.md#dashboard-and-credentials).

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

## Troubleshooting

An expired session brings back the sign-in form. A 403 indicates insufficient access. For a 404, check whether the resource still exists or return to the dashboard. If the loaded console shows 503, check the gateway and network and retry. When the server is fully offline, a fresh browser tab may show its own network error.

| Symptom | First check |
|---|---|
| Client cannot connect | Check TCP 7443, the gateway address and both modes. An official frp peer requires `--mode frp`. |
| Authentication fails | Use the Connection Key from the right gateway. The admin password belongs to the dashboard. Check the clock and the configured CA for file-based TLS. |
| Port registration fails | Check `auth.allow_ports`, the control and dashboard ports, and existing listeners. |
| Mapping exists but requests fail | Test the target from the client’s network namespace. Verify application authentication and the protocol used by the caller. |
| Two clients conflict | Give each a different `client_id` and a separate gateway port. |
| Configuration is ambiguous | Choose the intended file with `-c`. Run `verify` before restarting. |
| Lost admin password | Run `rfrps admin reset` in the gateway directory and restart. See [credential handling](configuration.md#dashboard-and-credentials). |

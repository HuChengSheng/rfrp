# rfrp

English · [简体中文](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md) · [Quick start](https://github.com/HuChengSheng/rfrp/blob/main/README.md#quick-start) · [Install](https://github.com/HuChengSheng/rfrp/blob/main/README.md#installation) · [Examples](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md) · [Docker](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md) · [Configuration](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md) · [frp mode](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md) · [Wiki](https://github.com/HuChengSheng/rfrp/wiki)

**rfrp — A high-performance, frp-compatible reverse proxy written in Rust.**

Run `rfrps` on a publicly reachable gateway and `rfrpc` beside your application. The client opens an outbound tunnel for TCP, UDP, HTTP or HTTPS traffic. The private host needs no public IP or inbound router rule.

[Download v0.3.1](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1) · [Local demo script](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md#run-a-local-demo) · [Upgrade guide](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#upgrade-and-rollback)

## Highlights

- **Two-command setup**: Native mode enables TLS 1.3, automatic certificates, and automatic Zstandard compression out of the box, saving config files on first run.
- **frp compatibility** — Use `--mode frp` for `rfrpc` with official `frps` or official `frpc` with `rfrps`. See the [migration checklist](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#before-you-switch) for differences from [frp v0.72.0](https://github.com/fatedier/frp/releases/tag/v0.72.0).
- **Performance** — In the [v0.3.0 benchmarks](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance.md), rfrp served **519.7% more HTTP requests/s** on short connections with multiplexing off and used **49.6% less combined CPU** at a fixed TCP download rate of 1 Gbit/s.
- **Full-featured**: TCP/UDP port forwarding, HTTP/HTTPS host routing, private services (PTCP/PUDP), virtual networking (VNET), OpenSSH `ssh -R` forwarding, and a built-in web dashboard.

## Quick start

Suppose your public server is `203.0.113.10` (with TCP `7443` open for the tunnel and `6000` for your service) and you want to expose a local app running on `127.0.0.1:8080`:

### 1. Start the server (gateway)

```sh
rfrps
```

On first run, `rfrps` creates `rfrps.toml` and prints a **Connection Key** for clients plus a dashboard password (in Docker or non-interactive runs, read them from `.rfrps-bootstrap`). Use a private working directory. Remove the temporary file after securely collecting the credentials.

### 2. Start the client on the private machine

Replace `203.0.113.10` with your server address and paste the **Connection Key** when prompted (input is hidden):

```sh
rfrpc -s 203.0.113.10 -m 6000:8080
```

Once connected, `rfrpc` saves `rfrpc.toml` so future runs only need `rfrpc`. Use `-m 0:8080` to request an automatically assigned port and run `rfrpc st` in a second terminal in the same directory to check the port number.

### 3. Test and inspect

Open `http://203.0.113.10:6000/` to reach your local app on port `8080`. On the server, inspect active clients and mappings at any time:

```sh
rfrps status
rfrps proxies -p 6000
```

> Use **v0.3.1** on both native endpoints. Native v0.2.0 and v0.1.1 peers cannot connect to this release. Mappings listen on all IPv4 interfaces by default. [`allow_ports`](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#connection-key-and-tls) limits which ports clients can register. Protect public services with their own authentication and use HTTPS where needed.

## Common setups

### Using config files

For manual setup, generate the shared key once with `(umask 077 && openssl rand -base64 32 > connection.key)`. Securely place the same file beside each configuration. Replace `203.0.113.10` with the gateway IP or hostname.

**Server `rfrps.toml`**

```toml
schema_version = 1
listen = "0.0.0.0:7443"

[auth]
token_file = "connection.key"
allow_ports = ["6000"]
```

**Client `rfrpc.toml`**

```toml
schema_version = 1
server = "203.0.113.10:7443"

[auth]
token_file = "connection.key"

[[services]]
name = "web"
type = "tcp"          # Or "udp"
port = 6000
target = "127.0.0.1:8080"
```

Run `rfrps -c rfrps.toml` and `rfrpc -c rfrpc.toml`. See more templates in the [examples index](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md).

### Working with official frp (`--mode frp`)

Check the TLS, authentication and plugin settings in your existing configuration. Keep the frp file format and use `--mode frp` on each endpoint you replace.

```sh
# Connect rfrpc to an existing frps
rfrpc --mode frp -c frpc.toml

# Accept existing frpc clients on rfrps
rfrps --mode frp -c frps.toml
```

See the [frp compatibility guide](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md), [migration checklist](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#before-you-switch), and [proxy examples](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-examples.md).

## Installation

| Method | Resources |
|---|---|
| Prebuilt binaries | [v0.3.1 archives](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1) (Linux, Windows, macOS, BSD, Android) · [Platform matrix & SHA-256](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#choose-an-archive) |
| Linux packages | [DEB & RPM packages](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#deb-and-rpm) · [Signed APT & DNF repositories](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#signed-linux-repositories) |
| Docker | [Server `huchengsheng/rfrps`](https://hub.docker.com/r/huchengsheng/rfrps) · [Client `huchengsheng/rfrpc`](https://hub.docker.com/r/huchengsheng/rfrpc) · [Docker & Compose guide](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md) |
| Build from source | `cargo build --locked --release --workspace --bins` · [Source build instructions](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#build-from-source) |

## Built-in dashboard

Starting `rfrps` without a configuration enables the dashboard on first run. The minimal files above leave it off. To enable it, add [`[web]`](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#dashboard-and-credentials) and restart the gateway. Open [http://127.0.0.1:7500/](http://127.0.0.1:7500/) on the gateway and sign in with the dashboard password to view clients, mappings, active connections and port traffic since startup. The screenshots show sample data in frp mode.

![Gateway dashboard overview](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/dashboard.png)

<details>
<summary>More screenshots: active connections and cumulative port traffic</summary>

![Active connections view](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/connections.png)

![Cumulative traffic by gateway port](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/traffic.png)

</details>

## Performance compared with frp

We tested the Linux amd64 releases of **rfrp v0.3.0 in native mode** and **frp v0.72.1** on one Docker host with TLS enabled and matching multiplexing settings. Percentages are medians of three paired changes.

- **HTTP short connections** — Requests per second increased by **519.7%** with multiplexing off and **184.9%** with it on.
- **TCP downloads at a fixed 1 Gbit/s** — Combined gateway and client CPU usage fell by **49.6%**.
- **Eight concurrent TCP downloads** — Aggregate throughput increased by **41.4%** with multiplexing enabled.

![Paired bar chart comparing rfrp and frp](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/performance.svg)

[Methodology & full results](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance.md) · [Raw CSV](https://github.com/HuChengSheng/rfrp/blob/main/docs/benchmark.csv) · [v0.3.1 release notes](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1)

## Documentation

| Topic | Guides |
|---|---|
| Install, CLI & operations | [Usage & CLI guide](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md) (CLI port flags, systemd service, [live reload](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#add-a-service-without-restarting), [backups](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#offline-backup-on-linux), [troubleshooting](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#troubleshooting)) |
| Ready-to-use examples | [Examples by scenario](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md) · [Starter `rfrps.toml`](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrps.toml) · [Starter `rfrpc.toml`](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrpc.toml) |
| Docker & Compose | [Docker deployment guide](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md) ([single-host demo](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md#single-host-demo), [two-host setup](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md#two-hosts), [UDP ports](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md#udp-mappings)) |
| Native configuration reference | [Native configuration](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md) ([accounts](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#tunnel-accounts), [UDP](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#udp-forwarding), [HTTP/HTTPS routing](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#shared-http-and-https-ports), [load balancing](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#load-balancing-and-health-checks), [private services](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#private-tcp-and-udp), [virtual network](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#virtual-network), [SSH forwarding](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#ssh-reverse-forwarding)) |
| Migrate or mix with frp | [frp compatibility](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md) · [58-feature matrix](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#frp-feature-compatibility) · [frp proxy examples](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-examples.md) · [frp settings](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-settings.md) |
| Embed in Rust applications | [Client SDK](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README.md) ([crates.io](https://crates.io/crates/rfrp-client/0.3.1)) · [Server SDK](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README.md) ([crates.io](https://crates.io/crates/rfrp-server/0.3.1)) |

## Contributing, security & license

- **Contributing**: Issues and pull requests are welcome in English or Chinese—[open an issue](https://github.com/HuChengSheng/rfrp/issues/new/choose), or read the [contribution guide](https://github.com/HuChengSheng/rfrp/blob/main/CONTRIBUTING.md) and [code of conduct](https://github.com/HuChengSheng/rfrp/blob/main/CODE_OF_CONDUCT.md).
- **Security**: Report vulnerabilities privately following the [security policy](https://github.com/HuChengSheng/rfrp/blob/main/SECURITY.md).
- **License**: [MIT License](https://github.com/HuChengSheng/rfrp/blob/main/LICENSE).

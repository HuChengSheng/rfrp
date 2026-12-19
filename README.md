# rfrp

English · [简体中文](README_zh.md) · [Install](#installation) · [Quick start](#quick-start) · [Examples](docs/examples/README.md) · [Docker](docs/docker.md) · [Configuration](docs/configuration.md)

**rfrp — A high-performance, frp-compatible reverse proxy written in Rust.**

Use rfrp for self-hosted NAT traversal and TCP port forwarding. Run `rfrps` on a reachable gateway and `rfrpc` on the private host. The client opens an outbound reverse tunnel, so it needs no public IP or inbound router rule. For example, you can share a web app running on your laptop at `127.0.0.1:8080` through port `6000` on the gateway.

When you follow the [quick start](#quick-start), rfrp runs in native mode, sets up TLS 1.3, generates a connection key, and saves the configuration on each host. Use the CLI or the built-in dashboard to find a client's port mappings and inspect the active connections for each mapping.

Already running [frp](https://github.com/fatedier/frp)? Use `--mode frp` to connect **rfrpc to frps** or **frpc to rfrps**. The compatibility baseline is **frp v0.72.0**. See the [compatibility guide](docs/frp.md), [feature table](docs/frp.md#frp-feature-compatibility) and [frp usage reference](docs/upstream/frp-v0.72.0.md).

## Performance compared with frp

With TCP multiplexing enabled, rfrp achieved **50.6% higher bidirectional throughput** than frp across eight concurrent streams of random data. In a separate test that opened a new TCP connection for each request, rfrp handled **25.0% more requests per second**. At a fixed load of 1 Gbit/s, the rfrp client and gateway together used **24.6% less CPU and 34.6% less resident memory** than their frp counterparts.

![With multiplexing enabled, rfrp delivered 50.6% higher throughput for random data and 144.8% higher throughput for Snappy-compressed logs. The 99th percentile of time to first byte was 19.7% lower for short connections.](docs/assets/throughput.svg)

We compared a development build of rfrp 0.1.0 running in frp mode with frp v0.72.0. Both used TLS and version 2 of the frp wire protocol. The load generator and backend ran in separate containers on the same Linux Docker host. See [how we tested with and without multiplexing](docs/performance.md) or [view the results of all 120 runs](docs/tcp-results.csv).

## Dashboard

Open [127.0.0.1:7500](http://127.0.0.1:7500/) in a browser on the gateway. Select a client to see its port mappings, then select a mapping to inspect its active connections. In current builds, the dashboard and monitoring views refresh every five seconds. Other views refresh on demand. [Port traffic and release checks](docs/configuration.md#dashboard-and-credentials) are available in the console.

The current source build is shown with sample data in compatibility mode, including five online clients, 50 mappings and 186 active connections. Select a mapping type in the chart to filter the list.

![Gateway dashboard showing TCP, HTTPS, HTTP, UDP, STCP and XTCP mappings, a 15-minute connection history, online clients and recent events.](docs/assets/dashboard.png)

<details>
<summary>See active connections, protocols, public ports and traffic</summary>

![Active connections showing peer addresses, ports, protocols, clients, bytes transferred in each direction, and when each connection opened.](docs/assets/connections.png)

</details>

<details>
<summary>Check traffic after connections close</summary>

**Port traffic** includes completed connections since the gateway started. In this example UDP port 5353 has no active connections and still shows 26.1 MiB of traffic.

![Gateway traffic by port, protocol, active and completed connections, uploads and downloads](docs/assets/traffic.png)

</details>

## Installation

| Deployment | Resources |
|---|---|
| Prebuilt binaries | [GitHub Releases](https://github.com/HuChengSheng/rfrp/releases/latest) · [Choose an OS and CPU architecture and verify SHA-256](docs/usage.md#choose-an-archive) |
| Linux packages | [DEB and RPM](docs/usage.md#deb-and-rpm) · [Signed APT and DNF repositories](docs/usage.md#signed-linux-repositories) |
| Docker | [Gateway image](https://hub.docker.com/r/huchengsheng/rfrps) · [Client image](https://hub.docker.com/r/huchengsheng/rfrpc) · [Compose demo and two-host deployment](docs/docker.md) |
| Build from source | [Cargo, Make and Docker builds](docs/usage.md#build-from-source) |

## Quick start

**Choose matching builds.** The TCP walkthrough works with a pair of v0.1.1 binaries or a pair built from the same current source. The two native versions cannot connect to each other. For native UDP, named accounts and live Store updates, [build both ends](docs/usage.md#build-from-source) and try the [local TCP and UDP demo](docs/examples/README.md#run-a-local-demo).

Install `rfrps` on the gateway and `rfrpc` on the private host. Put each program on its host's `PATH` and start in an empty directory accessible only to you. To try it on one machine, use the [Docker Compose demo with a sample HTTP server](docs/docker.md#single-host-demo).

### 1. Start the gateway

Run this command on a machine the client can reach on TCP port 7443.

```sh
rfrps
```

On the first run, `rfrps` creates `rfrps.toml`. Send the **Connection Key** to the client over a trusted channel. Keep the dashboard password on the gateway. If you run `rfrps` in Docker or in a non-interactive session, retrieve both credentials from the private `.rfrps-bootstrap` file.

### 2. Publish a local service

By default, the gateway listens for connections to mapped ports on **all IPv4 interfaces**. Anyone who can reach port 6000 on the gateway can connect to the service. The Connection Key authenticates the tunnel client. Before publishing the service, configure access controls for your app and [restrict the mapping](docs/configuration.md#gateway) as needed.

On the machine running your app, replace `192.168.1.3` with the gateway's address and run the following command. Enter the Connection Key when prompted. The terminal hides your input.

```sh
rfrpc -s 192.168.1.3 -m 6000:8080
```

After the first successful registration, `rfrpc` saves its configuration in `rfrpc.toml`. To reconnect later, run `rfrps` and `rfrpc` from their original working directories.

With both peers built from current source, `-m 0:8080` requests a [free gateway port](docs/configuration.md#automatic-port-assignment). Run `rfrpc st` to find the assigned number and use it in place of 6000 below.

### 3. Check the tunnel

If the app serves HTTP, open `http://192.168.1.3:6000/` in a browser on another machine, using your gateway's address. Run the following commands on the gateway to check its status, the mapping, and any active connections.

```sh
rfrps status
rfrps proxies -p 6000
rfrps conn -p 6000 -j
```

With current source builds, native clients use [automatic Zstandard compression](docs/configuration.md#compression) by default. Set `compression = "off"` on a service in `rfrpc.toml` to disable it. Use `rfrps client --comp` to see the policy for each mapping. If you run v0.1.1, [upgrade both native endpoints together](docs/usage.md#upgrade-and-rollback).

## Documentation

| Task | Guide |
|---|---|
| Choose a working example or run a local end-to-end demo | [Examples by use case](docs/examples/README.md) · [TCP and UDP demo](docs/examples/dual/demo.py) |
| Map ports, reload services, run under systemd or troubleshoot | [Usage and CLI](docs/usage.md) |
| Start with annotated configuration files | [Gateway rfrps.toml](docs/examples/rfrps.toml) · [Client rfrpc.toml](docs/examples/rfrpc.toml) · [Run the pair](docs/configuration.md#run-the-sample-pair) |
| Configure TLS, credentials, allowed ports, compression or the dashboard | [Native configuration](docs/configuration.md) |
| Give clients separate credentials and ports | [Tunnel accounts](docs/configuration.md#tunnel-accounts) · [Token and mTLS on one gateway](docs/configuration.md#mixed-token-and-mtls-example) |
| Forward UDP or use both TCP and UDP on one port with current source builds | [Native UDP](docs/configuration.md#udp-forwarding) · [Docker ports](docs/docker.md#udp-mappings) |
| Share a port by hostname and path, pass TLS through or terminate HTTPS with current source builds | [Native HTTP and HTTPS](docs/configuration.md#shared-http-and-https-ports) |
| Route TCP by CONNECT destination or limit traffic with current source builds | [Shared TCP listener](docs/configuration.md#shared-tcp-over-connect) · [Bandwidth limits](docs/configuration.md#bandwidth-limits) |
| Balance backend traffic, check health and forward visitor addresses | [Load balancing and health checks](docs/configuration.md#load-balancing-and-health-checks) · [PROXY protocol](docs/configuration.md#forwarding-source-addresses) |
| Let authorized devices connect without a public application port | [Native PTCP and PUDP](docs/configuration.md#private-tcp-and-udp) |
| Connect virtual hosts or use an existing SSH client | [Virtual network](docs/configuration.md#virtual-network) · [SSH reverse forwarding](docs/configuration.md#ssh-reverse-forwarding) |
| Inspect quotas and change mappings while running | [Gateway API](docs/usage.md#read-only-gateway-api) · [Store](docs/configuration.md#persistent-mappings) · [Reload](docs/configuration.md#reload) |
| Prepare for maintenance | [Drain a client](docs/usage.md#drain-and-stop-a-client) · [Backup and restore](docs/usage.md#offline-backup-on-linux) · [Rollback](docs/usage.md#upgrade-and-rollback) |
| Keep an existing frp endpoint or use UDP, HTTP, STCP and XTCP | [frp compatibility](docs/frp.md) · [Upstream examples](docs/upstream/frp-v0.72.0.md) |
| Compare throughput, latency, CPU time and memory | [Benchmarks](docs/performance.md) · [CSV](docs/tcp-results.csv) |
| Embed either endpoint in Rust | [Client SDK and examples](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README.md) · [Server SDK and examples](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README.md) · [rfrp-client](https://crates.io/crates/rfrp-client) · [rfrp-server](https://crates.io/crates/rfrp-server) |

## License

rfrp is available under the [MIT License](LICENSE). The bundled frp reference retains its [Apache 2.0 license](docs/upstream/LICENSE).

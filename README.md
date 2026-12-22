# rfrp

English · [简体中文](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md) · [Install](https://github.com/HuChengSheng/rfrp/blob/main/README.md#installation) · [Quick start](https://github.com/HuChengSheng/rfrp/blob/main/README.md#quick-start) · [Examples](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md) · [Docker](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md) · [Configuration](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md)

**rfrp — A high-performance, frp-compatible reverse proxy written in Rust.**

[Download v0.3.0](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.0) · [Upgrade guide](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#upgrade-and-rollback) · [Run the local demo](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md#run-a-local-demo)

Run `rfrps` on a reachable gateway and `rfrpc` on the private host. The client opens an outbound tunnel, so the private host needs no public IP or inbound router rule. Forward TCP or UDP, route HTTP and HTTPS by hostname, or give selected clients access to private services. For example, you can share a web app running on your laptop at `127.0.0.1:8080` through port `6000` on the gateway.

When you follow the [quick start](https://github.com/HuChengSheng/rfrp/blob/main/README.md#quick-start), rfrp runs in native mode, sets up TLS 1.3, generates a connection key, and saves the configuration on each host. Use the CLI or the built-in dashboard to find a client's port mappings and inspect the active connections for each mapping.

Already running [frp](https://github.com/fatedier/frp)? Use `--mode frp` to connect **rfrpc to frps** or **frpc to rfrps**. The compatibility baseline is **frp v0.72.0**. [Replace one endpoint](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md), [review the migration checklist](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#before-you-switch) or [look up a tested feature](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#frp-feature-compatibility).

## Performance compared with frp

**519.7% more HTTP requests per second** on short connections with tunnel multiplexing off and **184.9% more with it on**. At a fixed TCP download rate of 1 Gbit/s, the gateway and client together used **49.6% less CPU**.

![Paired bars comparing rfrp and frp. Eight concurrent TCP downloads delivered 41.4% higher throughput. TCP short connections saw 56.9% lower P99 time to first byte. Tunnel traffic per MiB of logs fell by 47.1%.](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/performance.svg)

We tested the Linux amd64 releases of **rfrp v0.3.0 in native mode** and **frp v0.72.1** on one Docker host. Both used TLS and matching multiplexing settings. Percentages are median changes across three alternating pairs of runs. [Method, full comparison and binary hashes](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance.md) · [Per-round data (CSV)](https://github.com/HuChengSheng/rfrp/blob/main/docs/benchmark.csv)

## What's new in v0.3.0

[Choose multiplexed or dedicated connections per service](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#tcp-multiplexing) on the same client. HTTP requests can reuse idle upstream connections while the gateway checks each request's route. The client adjusts spare connections as demand changes. [Read the release notes](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.0)

## Dashboard

Open [127.0.0.1:7500](http://127.0.0.1:7500/) in a browser on the gateway. Select a client to see its port mappings, then select a mapping to inspect its active connections. The dashboard and monitoring views refresh every five seconds. Other views refresh on demand. [Port traffic and release checks](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#check-a-running-service) are available in the console.

The screenshots use sample data in compatibility mode, including five online clients, 50 mappings and 186 active connections. Select a mapping type in the chart to filter the list.

![Gateway dashboard showing TCP, HTTPS, HTTP, UDP, STCP and XTCP mappings, a 15-minute connection history, online clients and recent events.](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/dashboard.png)

<details>
<summary>See active connections, protocols, public ports and traffic</summary>

![Active connections showing peer addresses, ports, protocols, clients, bytes transferred in each direction, and when each connection opened.](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/connections.png)

</details>

<details>
<summary>Check traffic after connections close</summary>

**Port traffic** includes completed connections since the gateway started. In this example UDP port 5353 has no active connections and still shows 26.1 MiB of traffic.

![Gateway traffic by port, protocol, active and completed connections, uploads and downloads](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/traffic.png)

</details>

## Installation

| Deployment | Resources |
|---|---|
| Prebuilt binaries | [v0.3.0 archives](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.0) · [Choose an OS and CPU architecture and verify SHA-256](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#choose-an-archive) |
| Linux packages | [DEB and RPM](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#deb-and-rpm) · [Signed APT and DNF repositories](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#signed-linux-repositories) |
| Docker | [Gateway image](https://hub.docker.com/r/huchengsheng/rfrps) · [Client image](https://hub.docker.com/r/huchengsheng/rfrpc) · [Compose demo and two-host deployment](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md) |
| Build from source | [Cargo, Make and Docker builds](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#build-from-source) |

## Quick start

**Use v0.3.0 on both ends in native mode.** Native v0.2.0 and v0.1.1 peers cannot connect to v0.3.0. [Upgrade the gateway and all native clients together](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#upgrade-and-rollback). Try the [local TCP and UDP demo](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md#run-a-local-demo) to see named accounts and live Store updates.

Install `rfrps` on the gateway and `rfrpc` on the private host. Put each program on its host's `PATH` and start in an empty directory accessible only to you. To try it on one machine, use the [Docker Compose demo with a sample HTTP server](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md#single-host-demo).

### 1. Start the gateway

Run this command on a machine the client can reach on TCP port 7443.

```sh
rfrps
```

On the first run, `rfrps` creates `rfrps.toml`. Send the **Connection Key** to the client over a trusted channel. Keep the dashboard password on the gateway. If you run `rfrps` in Docker or in a non-interactive session, retrieve both credentials from the private `.rfrps-bootstrap` file.

### 2. Publish a local service

By default, the gateway listens for connections to mapped ports on **all IPv4 interfaces**. Anyone who can reach port 6000 on the gateway can connect to the service. The Connection Key authenticates the tunnel client. Before publishing the service, configure access controls for your app and [restrict the mapping](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#gateway) as needed.

On the machine running your app, replace `192.168.1.3` with the gateway's address and run the following command. Enter the Connection Key when prompted. The terminal hides your input.

```sh
rfrpc -s 192.168.1.3 -m 6000:8080
```

After the first successful registration, `rfrpc` saves its configuration in `rfrpc.toml`. To reconnect later, run `rfrps` and `rfrpc` from their original working directories.

Use `-m 0:8080` to request a [free gateway port](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#automatic-port-assignment). Run `rfrpc st` to find the assigned number and use it in place of 6000 below.

### 3. Check the tunnel

If the app serves HTTP, open `http://192.168.1.3:6000/` in a browser on another machine, using your gateway's address. Run the following commands on the gateway to check its status, the mapping, and any active connections.

```sh
rfrps status
rfrps proxies -p 6000
rfrps conn -p 6000 -j
```

Native clients use [automatic Zstandard compression](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#compression) by default. Set `compression = "off"` on a service in `rfrpc.toml` to disable it. Use `rfrps client --comp` to see the policy for each mapping.

## Documentation

| Task | Guide |
|---|---|
| Choose a working example or run a local end-to-end demo | [Examples by use case](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README.md) · [TCP and UDP demo](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/dual/demo.py) |
| Map ports, reload services, run under systemd or troubleshoot | [Usage and CLI](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md) |
| Start with annotated configuration files | [Gateway rfrps.toml](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrps.toml) · [Client rfrpc.toml](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrpc.toml) · [Run the pair](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#run-the-sample-pair) |
| Configure TLS, credentials, allowed ports, compression or the dashboard | [Native configuration](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md) |
| Give clients separate credentials and ports | [Tunnel accounts](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#tunnel-accounts) · [Token and mTLS on one gateway](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#mixed-token-and-mtls-example) |
| Forward UDP or use both TCP and UDP on one port | [Native UDP](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#udp-forwarding) · [Docker ports](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker.md#udp-mappings) |
| Share a port by hostname and path, pass TLS through or terminate HTTPS | [Native HTTP and HTTPS](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#shared-http-and-https-ports) |
| Route TCP by CONNECT destination or limit traffic | [Shared TCP listener](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#shared-tcp-over-connect) · [Bandwidth limits](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#bandwidth-limits) |
| Balance backend traffic, check health and forward visitor addresses | [Load balancing and health checks](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#load-balancing-and-health-checks) · [PROXY protocol](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#forwarding-source-addresses) |
| Let authorized devices connect without a public application port | [Native PTCP and PUDP](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#private-tcp-and-udp) |
| Connect virtual hosts or use an existing SSH client | [Virtual network](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#virtual-network) · [SSH reverse forwarding](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#ssh-reverse-forwarding) |
| Inspect quotas and change mappings while running | [Gateway API](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#read-only-gateway-api) · [Store](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#persistent-mappings) · [Reload](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#reload) |
| Prepare for maintenance | [Drain a client](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#drain-and-stop-a-client) · [Backup and restore](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#offline-backup-on-linux) · [Rollback](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#upgrade-and-rollback) |
| Keep an existing frp endpoint or use UDP, HTTP, STCP and XTCP | [frp compatibility](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md) · [Configuration examples for mixed deployments](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-examples.md) |
| Compare throughput, latency, CPU time and memory | [Benchmarks](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance.md) · [CSV](https://github.com/HuChengSheng/rfrp/blob/main/docs/benchmark.csv) |
| Embed either endpoint in Rust | [Client SDK and examples](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/README.md) · [Server SDK and examples](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/README.md) · [rfrp-client 0.3.0](https://crates.io/crates/rfrp-client/0.3.0) · [rfrp-server 0.3.0](https://crates.io/crates/rfrp-server/0.3.0) |

## Contributing

[Report a bug, suggest a feature or ask a question](https://github.com/HuChengSheng/rfrp/issues/new/choose). We welcome issues and pull requests in English or Chinese. See the [contribution guide](https://github.com/HuChengSheng/rfrp/blob/main/CONTRIBUTING.md) and [code of conduct](https://github.com/HuChengSheng/rfrp/blob/main/CODE_OF_CONDUCT.md).

## Security

See the [security policy](https://github.com/HuChengSheng/rfrp/blob/main/SECURITY.md) for supported versions and how to report a vulnerability privately.

## License

rfrp is available under the [MIT License](https://github.com/HuChengSheng/rfrp/blob/main/LICENSE).

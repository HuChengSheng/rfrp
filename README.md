# rfrp

English · [简体中文](README_zh.md) · [Quick start](#quick-start) · [Configuration](docs/configuration.md)

**rfrp is a reverse proxy written in Rust.** Run `rfrps` on a gateway that the client can reach. Run `rfrpc` on the machine hosting your private service. The client opens an outbound tunnel to the gateway. For example, you can map port 6000 on the gateway to a web app listening on `127.0.0.1:8080` on your laptop.

When you follow the [quick start](#quick-start), rfrp runs in native mode, sets up TLS 1.3, generates a connection key, and saves the configuration on each host. Use the CLI or the built-in dashboard to find a client's port mappings and inspect the active connections for each mapping.

Already running [frp](https://github.com/fatedier/frp)? Use `--mode frp` to connect **rfrpc to frps** or **frpc to rfrps**. The compatibility baseline is **frp v0.72.0**. See the [compatibility guide](docs/frp.md) and the [frp usage reference](docs/upstream/frp-v0.72.0.md).

## Performance compared with frp

With TCP multiplexing enabled, rfrp achieved **50.6% higher bidirectional throughput** than frp across eight concurrent streams of random data. In a separate test that opened a new TCP connection for each request, rfrp handled **25.0% more requests per second**. At a fixed load of 1 Gbit/s, the rfrp client and gateway together used **24.6% less CPU and 34.6% less resident memory** than their frp counterparts.

![With multiplexing enabled, rfrp delivered 50.6% higher throughput for random data and 144.8% higher throughput for Snappy-compressed logs. The 99th percentile of time to first byte was 19.7% lower for short connections.](docs/assets/throughput.svg)

We compared a development build of rfrp 0.1.0 running in frp mode with frp v0.72.0. Both used TLS and version 2 of the frp wire protocol. The load generator and backend ran in separate containers on the same Linux Docker host. See [how we tested with and without multiplexing](docs/performance.md) or [view the results of all 120 runs](docs/tcp-results.csv).

## Dashboard

Open [127.0.0.1:7500](http://127.0.0.1:7500/) in a browser on the gateway. Select a client to see its port mappings, then select a mapping to inspect its active connections. The read-only dashboard refreshes every five seconds.

The dashboard below shows sample data in compatibility mode, with five online clients, 50 mappings, and 186 active connections. Select a mapping type in the chart to filter the list.

![Gateway dashboard showing TCP, HTTPS, HTTP, UDP, STCP and XTCP mappings, a 15-minute connection history, online clients and recent events.](docs/assets/dashboard.png)

<details>
<summary>See active connections, protocols, public ports and traffic</summary>

![Active connections showing peer addresses, ports, protocols, clients, bytes transferred in each direction, and when each connection opened.](docs/assets/connections.png)

</details>

## Quick start

Choose a trusted, writable directory on each host. The commands below assume that `rfrps` is on the gateway's `PATH` and `rfrpc` is on the client's `PATH`. See the [installation instructions for source builds and Docker](docs/usage.md#installation).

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

### 3. Check the tunnel

If the app serves HTTP, open `http://192.168.1.3:6000/` in a browser on another machine, using your gateway's address. Run the following commands on the gateway to check its status, the mapping, and any active connections.

```sh
rfrps status
rfrps proxies -p 6000
rfrps conn -p 6000 -j
```

## Documentation

| Task | Guide |
|---|---|
| Build, run in Docker, map several ports or troubleshoot a connection | [Usage and CLI](docs/usage.md) |
| Choose an archive, Linux package or image | [Releases and distribution](docs/releases.md) |
| Configure APT or DNF | [Signed Linux repositories](docs/releases.md#signed-linux-repositories) |
| Configure TLS, credentials, allowed ports, compression or the dashboard | [Native configuration](docs/configuration.md) |
| Keep an existing frp endpoint or use UDP, HTTP, STCP and XTCP | [frp compatibility](docs/frp.md) · [Upstream examples](docs/upstream/frp-v0.72.0.md) |
| Compare throughput, latency, CPU time and memory | [Benchmarks](docs/performance.md) · [CSV](docs/tcp-results.csv) |
| Embed either endpoint in Rust | [Client SDK](sdk/rust/client/README.md) · [Server SDK](sdk/rust/server/README.md) |

## License

rfrp is available under the [MIT License](LICENSE). The bundled frp reference retains its [Apache 2.0 license](docs/upstream/LICENSE).

# rfrp v0.3.0 native vs frp v0.72.1

[Overview](../README.md) · [简体中文](performance_zh.md) · [Three paired rounds (CSV)](benchmark.csv)

We compared native `rfrpc + rfrps` with `frpc + frps` from [frp v0.72.1](https://github.com/fatedier/frp/releases/tag/v0.72.1) using frp wire v1. Both pairs used the same tunnel multiplexing setting in each row. Higher request rates and throughput are better. Lower latency, resource use at a fixed rate and tunnel traffic per MiB are better.

| Workload | Mux | frp | rfrp | Change |
|---|---|---:|---:|---:|
| HTTP short · requests/s | Off | 3,942 | 24,470 | **+519.7%** |
| HTTP short · requests/s | On | 7,487 | 21,125 | **+184.9%** |
| HTTP short · P99 TTFB (ms) | Off | 32.36 | 2.17 | **−93.3%** |
| HTTP short · P99 TTFB (ms) | On | 10.30 | 2.51 | **−74.9%** |
| HTTPS passthrough · requests/s | On | 2,449 | 2,811 | **+14.8%** |
| HTTPS passthrough · P99 TTFB (ms) | On | 4.91 | 3.71 | **−24.6%** |
| TCP short · requests/s | Off | 2,329 | 3,380 | **+46.8%** |
| TCP short · P99 TTFB (ms) | Off | 9.04 | 3.98 | **−56.9%** |
| TCP download · 8 streams (MiB/s) | On | 720 | 1,031 | **+41.4%** |
| TCP at 1 Gbit/s · CPU cores | On | 0.806 | 0.412 | **−49.6%** |
| TCP at 1 Gbit/s · RSS (MiB) | On | 50.8 | 44.5 | **−12.5%** |
| QUIC download · 1 stream (MiB/s) | On | 524 | 704 | **+36.8%** |
| QUIC upload · 1 stream (MiB/s) | On | 538 | 358 | **−33.5%** |
| Compressed logs · 8 streams (MiB/s) | On | 1,127 | 906 | **−19.2%** |
| Tunnel KiB per MiB of logs | On | 482.2 | 255.0 | **−47.1%** |

**Choosing settings.** HTTP short connections improved with either setting. Compare uploads and downloads separately. For repetitive logs, rfrp used 47.1% fewer tunnel bytes per MiB while throughput on this host fell by 19.2%. If you have spare bandwidth and prioritize throughput, try [`compression = "off"`](configuration.md#compression).

## Method

- One Linux/amd64 Docker host ran one pair at a time in fresh containers. The gateway and client each had 2 logical CPUs and 1 GiB of RAM. The load generator and origin each had a separate container and 4 logical CPUs.
- Both pairs used TLS, gateway certificate verification, token authentication and a client pool size of one. Only the log test enabled compression, with Snappy on frp and `auto` on rfrp. Tunnel traffic counts both directions at the client's tunnel interface, including warm-up and protocol overhead.
- Three rounds alternated the order of the two pairs. Each run had a 3-second warm-up and 10 seconds of measurement. We show each product’s median. Change is the median of `(rfrp / frp − 1) × 100%` within each pair. It can differ from the ratio of the displayed medians.
- HTTP used 32 concurrent visitors, a new connection per request and 4 KiB JSON responses. TCP short connections used 8 concurrent visitors and a 1 KiB echo. Time to first byte (TTFB) includes the dial. We checked request IDs, payloads and closure, plus sequence numbers and SHA-256 per block for bulk transfers. At 1 Gbit/s across 8 downloads, CPU and RSS are the combined averages for the gateway and client.

These short, same-host measurements apply only to the workloads shown. Each implementation could reuse upstream connections after HTTP visitors disconnected. HTTPS used 8 concurrent visitors, 4 KiB responses and a fresh TLS 1.3 handshake per request. The first test origin closed without reading the peer’s shutdown response. Both products were retested with the origin waiting for TLS EOF. Only the three complete pairs are included.

We used the binaries from the [Linux amd64 release archive](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.0/rfrp_0.3.0_linux_amd64.tar.gz) directly. Their SHA-256 hashes after extraction are shown below.

```text
rfrpc  eef2191424fbec8b711cd79689efd5c165baddf5d9a571d5208172291583a1ba
rfrps  3bdc9c8b4326a85132a93cef583854230fcfbb54ea95cb4be4c386829d69cb3e
```

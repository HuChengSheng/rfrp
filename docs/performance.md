# rfrp v0.3.0 native vs frp v0.72.1

[Overview](../README.md) · [简体中文](performance_zh.md) · [Three paired rounds (CSV)](benchmark.csv)

We compared native `rfrpc + rfrps` with `frpc + frps` from [frp v0.72.1](https://github.com/fatedier/frp/releases/tag/v0.72.1) using frp wire v1. Both pairs used the same tunnel multiplexing setting in each row. Higher request rates and throughput are better. Lower latency, resource use at a fixed rate and tunnel traffic per MiB are better.

| Workload | Mux | frp | rfrp | Change |
|---|---|---:|---:|---:|
| HTTP short · requests/s | Off | 3,725 | 23,374 | **+513.9%** |
| HTTP short · requests/s | On | 7,213 | 19,917 | **+176.9%** |
| HTTP short · P99 TTFB (ms) | Off | 34.55 | 2.25 | **−93.4%** |
| HTTP short · P99 TTFB (ms) | On | 9.95 | 2.71 | **−72.7%** |
| TCP short · requests/s | Off | 2,226 | 3,316 | **+49.1%** |
| TCP short · P99 TTFB (ms) | Off | 9.79 | 3.86 | **−60.0%** |
| TCP download · 8 streams (MiB/s) | On | 694 | 1,280 | **+83.2%** |
| TCP at 1 Gbit/s · CPU cores | On | 0.820 | 0.420 | **−48.9%** |
| TCP at 1 Gbit/s · RSS (MiB) | On | 50.4 | 43.8 | **−13.2%** |
| QUIC download · 1 stream (MiB/s) | On | 501 | 705 | **+40.9%** |
| QUIC upload · 1 stream (MiB/s) | On | 511 | 361 | **−29.2%** |
| Compressed logs · 8 streams (MiB/s) | On | 1,077 | 875 | **−18.8%** |
| Tunnel KiB per MiB of logs | On | 482.3 | 255.0 | **−47.1%** |

**Choosing settings.** HTTP short connections improved with either setting. Compare uploads and downloads separately. For repetitive logs, rfrp used 47.1% fewer tunnel bytes per MiB while throughput on this host fell by 18.8%. If you have spare bandwidth and prioritize throughput, try [`compression = "off"`](configuration.md#compression).

## Method

- One Linux/amd64 Docker host ran one pair at a time in fresh containers. The gateway and client each had 2 logical CPUs and 1 GiB of RAM. The load generator and origin each had a separate container and 4 logical CPUs.
- Both pairs used TLS, gateway certificate verification, token authentication and a client pool size of one. Only the log test enabled compression, with Snappy on frp and `auto` on rfrp. Tunnel traffic counts both directions at the client's tunnel interface, including warm-up and protocol overhead.
- Three rounds alternated the order of the two pairs. Each run had a 3-second warm-up and 10 seconds of measurement. We show each product’s median. Change is the median of `(rfrp / frp − 1) × 100%` within each pair. It can differ from the ratio of the displayed medians.
- HTTP used 32 concurrent visitors, a new connection per request and 4 KiB JSON responses. TCP short connections used 8 concurrent visitors and a 1 KiB echo. Time to first byte (TTFB) includes the dial. We checked request IDs, payloads and closure, plus sequence numbers and SHA-256 per block for bulk transfers. At 1 Gbit/s across 8 downloads, CPU and RSS are the combined averages for the gateway and client.

These short, same-host measurements apply only to the workloads shown. Each implementation could reuse upstream connections after HTTP visitors disconnected. A separate HTTPS short-connection test passed body checks but recorded work connection resets, so it did not pass closure checks in every round and is excluded.

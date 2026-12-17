# TCP benchmarks

[Overview](../README.md) · [简体中文](performance_zh.md) · [All 120 runs](tcp-results.csv)

On December 17, 2026 we compared [frp v0.72.0](https://github.com/fatedier/frp/tree/bafec21abce5f91ae4a05b4bd19c55543c263128) with the rfrp 0.1.0 development build on one Linux/amd64 Docker host. The frp pair used frpc and frps. The rfrp pair used rfrpc and rfrps in frp mode. Both used TLS, wire v2 and four prewarmed work connections.

![Throughput, requests, latency, CPU and memory with multiplexing enabled](assets/throughput.svg)

The chart shows multiplexed runs. Each metric has its own scale starting at zero. The tables show each pair's median across six rounds. We calculate `(rfrp / frp − 1) × 100%` within each round and take the median of those changes. This can differ from the ratio of the two displayed medians. Higher throughput and request rates are better. Lower latency and lower resource use at the same load are better.

## Long-lived streams

Throughput counts application bytes in both directions in MiB/s. Every block has an equal-sized echo, so the average one-way rate is half the value shown. Compressed workloads count bytes after decompression.

| Workload | TCP mux | frp | rfrp | Paired change |
|---|---|---:|---:|---:|
| One stream, random | On | 674.8 | 1,064.7 | +56.7% |
| One stream, random | Off | 705.4 | 682.5 | −3.2% |
| Eight streams, random | On | 888.4 | 1,316.3 | +50.6% |
| Eight streams, random | Off | 1,772.9 | 2,134.0 | +18.4% |
| Eight streams, logs + Snappy | On | 1,192.8 | 2,984.4 | +144.8% |
| Eight streams, logs + Snappy | Off | 2,574.7 | 3,733.6 | +44.5% |

Both pairs delivered more throughput on eight random streams with multiplexing disabled. The benchmark opens the streams before timing, so multiplexing saves little setup time while the streams still share one TCP connection. With multiplexing disabled, rfrp had lower single-stream throughput in four of six rounds. The synthetic logs compress well. Comparing the log and random rows cannot isolate the effect of compression.

## Short connections

Each sequential request opens a new TCP connection, sends 256 bytes, checks the complete echo and waits for EOF. Time to first byte starts before dialing and ends when the first response byte arrives. We take the median of six per-round nearest-rank percentiles.

| Metric | TCP mux | frp | rfrp | Paired change |
|---|---|---:|---:|---:|
| Requests/s | On | 963.4 | 1,202.6 | +25.0% |
| Requests/s | Off | 982.3 | 1,214.2 | +23.3% |
| First byte P50, µs | On | 870.9 | 766.0 | −11.9% |
| First byte P50, µs | Off | 894.3 | 738.6 | −17.3% |
| First byte P99, µs | On | 1,187.1 | 955.5 | −19.7% |
| First byte P99, µs | Off | 1,437.2 | 986.3 | −31.0% |

## CPU and memory at a fixed rate

Eight streams shared a combined 1 Gbit/s budget across both directions. Both pairs sustained about 119.2 MiB/s. CPU use in logical cores and mean resident memory (RSS) include both endpoints.

| Metric | TCP mux | frp | rfrp | Paired change |
|---|---|---:|---:|---:|
| CPU cores | On | 0.470 | 0.354 | −24.6% |
| CPU cores | Off | 0.294 | 0.282 | −3.7% |
| RSS, MiB | On | 56.6 | 37.2 | −34.6% |
| RSS, MiB | Off | 50.5 | 37.1 | −26.8% |

At saturation the pairs processed different amounts of data. For example, on eight compressed log streams with multiplexing off, rfrp used 3.97 cores and frp used 3.59. Mean combined cgroup memory was 209.1 and 184.1 MiB respectively. RSS and cgroup accounting treat shared pages, kernel memory and caches differently.

## Method and scope

- An internal Docker network on WSL2 connected four separate containers for the load generator, gateway, client and echo backend. Each proxy endpoint had two logical CPUs and 1 GiB of memory. Go GOMAXPROCS and Tokio worker count were both two. The generator and backend each had four logical CPUs. CPU sets did not overlap.
- The client verified the TLS certificate against the configured CA and server name. Both pairs used token authentication and disabled extra per-proxy encryption. Only the log workload used Snappy. We ran the multiplexed batch first, followed by the non-multiplexed batch. Each workload had six rounds, with frp first in odd rounds and rfrp first in even rounds. Only one pair ran at a time. Each run used fresh containers and a fresh network.
- Runs warmed up for ten seconds and measured at least 60 seconds. Long streams checked stream IDs, sequence numbers and payload SHA-256 for each 128 KiB block. Timing included the final echo and shutdown. Short requests used byte-for-byte checks. The backend independently counted frames and bytes. All 120 runs completed on the first attempt, covering 1,570,793 short requests and about 6.97 TiB of bidirectional application data.
- Separate observers sampled cgroup v2 CPU time and process RSS every 250 ms. CPU cores equal CPU time divided by elapsed time in the measurement window. Each CSV row represents one run. Pair rows by `workload`, `tcp_mux` (1 for on, 0 for off) and `round`. Peak RSS includes startup and warmup. Empty cells indicate inapplicable metrics.
- These measurements cover TCP echo on one Docker host. WAN traffic, mixed deployments, native mode and other transports need separate measurements. An earlier build timed out on some multiplexed Snappy runs. All data here comes from the revised build with a bounded receive window and updated key exchange preference.

## Binary fingerprints

| Binary | SHA-256 |
|---|---|
| `frps` | `0c03f7423d0b316ad06d9628a1df59fdcc603dc825fa60a37fcd297be2a5ea96` |
| `frpc` | `b35fd62a0d78b5e11735d598cc8319acf8b24bd53c1be7bcd4e6cacc3cab5c05` |
| `rfrps` | `ae50af0c1eb9cd96007332312b9ff4e013ee8631f73db270f4c68c321d45501b` |
| `rfrpc` | `addc8fc0c6c5115ec29b8303bfc15860f967d4ec5b2437af77168e20873b8f47` |

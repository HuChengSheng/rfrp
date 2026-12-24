# rfrp-client

[简体中文](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README_zh.md) · [API docs](https://docs.rs/rfrp-client/0.3.1/rfrp_client/) · [Examples](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/client/examples) · [Repository](https://github.com/HuChengSheng/rfrp)

Embed an `rfrp` tunnel client directly inside your Tokio application (supports both native mode and official frp v0.72.0 compatibility mode; external `TokenSourceExec` credential helpers are disabled by default).

| Mode | Entry point | Compatible peer |
|---|---|---|
| Native | `NativeClient::start` | Matching v0.3.1 `rfrps` or `rfrp-server` |
| frp | `Client::start_frp` | Official `frps` v0.72.0 or `rfrps --mode frp` |

## 1. Add the dependency

Install from [crates.io](https://crates.io/crates/rfrp-client/0.3.1) (requires Rust 1.97.1+, a C/C++ compiler, CMake, and Perl):

```toml
[dependencies]
rfrp-client = "0.3.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## 2. Minimal native client

Point `NativeClient::start` at a config file (see [native configuration](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md) and [`native_client.toml`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/examples/native_client.toml), full example in [`native_client.rs`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/examples/native_client.rs)):

```rust
use rfrp_client::NativeClient;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let client = NativeClient::start("native_client.toml").await?;
    println!("Client status: {}", client.status());
    tokio::signal::ctrl_c().await?;
    client.close().await
}
```

`NativeClient::start` starts registration in the background. The first `status()` call can show a connecting client. Before sending traffic, wait for `phase = "online"` and `status = "running"` on the intended service. `close()` cancels the worker and waits for cleanup. Drain outstanding requests in your application first if they must finish.

**Common lifecycle methods:**

| Task | Method |
|---|---|
| Inspect mappings & counters | `client.status()` (`phase == "online"`, `services[].status == "running"`, and `services[].work`) |
| Query gateway route health | `client.health().await` (reads `services[i].route_health.state` from the gateway) |
| Live-reload config file | Set `local_reload = true`, preview with `client.reload(true, None).await?`, then pass `preview_id` to `client.reload(false, Some(id)).await?` |
| Edit persistent mappings | Enable `local_reload`, `dynamic_services` and `store_file` before startup. Use a writable directory and authorized ports. Read `revision` with `client.store()?` and call `client.edit_store(change, Some(rev), dry_run).await?`. |
| Stop | `client.close().await?` cancels reconnects and joins the worker. |

The native example grants only `6000`. Before adding `6001`, change `allow_ports` under `[auth]` in `native_server.toml` to `["6000-6001"]`. Add `local_reload = true`, `dynamic_services = true` and `store_file = "routes.store"` before the first table in `native_client.toml`.

To build both SDK example pairs from a [source checkout](https://github.com/HuChengSheng/rfrp/tree/v0.3.1):

```sh
cargo build --locked -p rfrp-client -p rfrp-server --examples
```

Copy `sdk/rust/server/examples/native_server.toml` and `sdk/rust/client/examples/native_client.toml` into a private folder. Run `(umask 077 && openssl rand -hex 32 > native.key)` there. Start `native_server` and `native_client` in separate terminals from that folder using absolute paths to the binaries under `target/debug/examples/`. Reach the local service on port 8080 through `127.0.0.1:6000`.

## Run the frp demo

Use `Client::start_frp` to load an official frp configuration (requires TLS with server certificate verification and a non-empty Token or OIDC credential; Web UI, metrics, Store, and VirtualNet stay disabled in embedded mode).

Generate `frp.token` and a local `gateway.crt` / `gateway.key` pair following the [single-machine frp setup](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#try-it-on-one-machine), then use `frpc.toml` and `src/main.rs` below:

### frpc.toml

```toml
# frp mode. Run the server example before starting this client.
serverAddr = "127.0.0.1"
serverPort = 7000
auth.method = "token"
auth.tokenSource.type = "file"
# frp mode resolves credential paths from the process working directory.
auth.tokenSource.file.path = "frp.token"
transport.tls.enable = true
# Trust the demo certificate and check its DNS name, even on loopback.
transport.tls.trustedCaFile = "gateway.crt"
transport.tls.serverName = "localhost"
transport.wireProtocol = "v2"

[[proxies]]
name = "web"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080 # Service on the client host.
remotePort = 6000 # Listener on the gateway.
```

### Embed the client

```rust
use rfrp_client::Client;
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| "frpc.toml".into());
    let mut client = Client::start_frp(path).await?;
    // A local revision can be applied before the gateway accepts the mapping.
    tokio::time::timeout(Duration::from_secs(15), client.wait_applied(1)).await??;
    println!("Local revision {} applied", client.revision());
    println!("Proxy status: {}", client.status());
    tokio::signal::ctrl_c().await?;
    let outcome = client.drain(Duration::from_secs(5)).await?;
    println!("Client shutdown: {outcome:?}");
    Ok(())
}
```

- Call `update(path)` or `replace_routes(proxies, visitors)` for live route updates and await `wait_applied(rev)`.
- Call `drain(grace)` to withdraw routes and wait for active streams, or `close()` to stop immediately.

## License

MIT. See the included LICENSE file.

# rfrp-server

[简体中文](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README_zh.md) · [API docs](https://docs.rs/rfrp-server/0.3.1/rfrp_server/) · [Examples](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/server/examples) · [Repository](https://github.com/HuChengSheng/rfrp)

Embed an `rfrp` reverse-proxy gateway directly inside your Tokio application to accept tunnels and expose mapped ports (supports native mode and official frp v0.72.0 compatibility mode; omits the built-in web dashboard, Prometheus listener, and external `TokenSourceExec` commands).

| Mode | Entry point | Compatible peer |
|---|---|---|
| Native | `NativeGateway::load` | Matching v0.3.1 `rfrpc`, `rfrp-client`, or OpenSSH clients |
| frp | `Gateway::load_frp` | Official `frpc` v0.72.0 or `rfrpc --mode frp` |

## 1. Add the dependency

Install from [crates.io](https://crates.io/crates/rfrp-server/0.3.1) (requires Rust 1.97.1+, a C/C++ compiler, CMake, and Perl):

```toml
[dependencies]
rfrp-server = "0.3.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## 2. Minimal native gateway

Load a gateway config (see [native configuration](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md) and [`native_server.toml`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/examples/native_server.toml), omitting `[web]` and `[metrics]`). Obtain the observer and reload handles before calling `serve_network()`. Drop the serving future to shut down (see [`native_server.rs`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/examples/native_server.rs)):

```rust
use rfrp_server::NativeGateway;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let gateway = NativeGateway::load("native_server.toml").await?;
    let observer = gateway.observer();
    tokio::select! {
        res = gateway.serve_network() => res,
        _ = tokio::signal::ctrl_c() => {
            println!("Status on exit: {}", observer.query("status", 0)?);
            Ok(())
        }
    }
}
```

In native mode the client supports Store operations and the gateway can enable an SSH listener. Embedded frp mode excludes Store and the frp SSH gateway. Both SDKs leave the built-in web console, Prometheus listeners and external credential commands disabled.

Obtain these handles before `serve_network()`. For reloads, call `preview().await?`, review the changes and call `apply(preview_id).await?`.

| Handle | Purpose |
|---|---|
| `gateway.observer()` | `query("status", 0)` for totals and cumulative traffic; `live("clients", cursor)` for paginated sessions |
| `gateway.users()` | Inspect or hot-reload `[auth]` / `[auth.users.*]` accounts and port grants |
| `gateway.shared_routes()` | Hot-reload `[[routes]]` on existing shared HTTP/HTTPS/TCP listeners |
| `gateway.private_policy()` | Hot-reload `[[private_services]]` private-access allowlists |
| `gateway.site_certificates()` | Rotate gateway-terminated HTTPS or TLS TCPMUX site certificates online |

Build all SDK examples from a [source checkout](https://github.com/HuChengSheng/rfrp/tree/v0.3.1) with `cargo build --locked -p rfrp-client -p rfrp-server --examples`.

## Run the frp demo

Use `Gateway::load_frp` to load an official `frps.toml` (requires `transport.tls.force = true` and a non-empty Token or OIDC policy; keep HTTP management, Prometheus, and the frp SSH gateway disabled).

Generate `frp.token` and a local `gateway.crt` / `gateway.key` pair following the [single-machine frp setup](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#try-it-on-one-machine), then run `frps.toml` with `src/main.rs` below:

### frps.toml

```toml
# frp mode. Keep both the tunnel and mapped services on loopback.
bindAddr = "127.0.0.1"
bindPort = 7000
proxyBindAddr = "127.0.0.1"
allowPorts = [{ single = 6000 }]
auth.method = "token"
auth.tokenSource.type = "file"
# frp mode resolves credential paths from the process working directory.
auth.tokenSource.file.path = "frp.token"
# Keep the private key on the gateway. Only share the certificate and token.
transport.tls.force = true
transport.tls.certFile = "gateway.crt"
transport.tls.keyFile = "gateway.key"
```

### Embed the server

```rust
use anyhow::Context;
use rfrp_server::Gateway;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| "frps.toml".into());
    let gateway = Gateway::load_frp(path).await?;
    let observer = gateway.observer();
    tokio::select! {
        result = gateway.serve_network() => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            let status = observer.query("status", 0)?;
            let clients = status["clients"].as_u64().context("missing client count")?;
            let proxies = status["proxies"].as_u64().context("missing mapping count")?;
            println!("Gateway status: {clients} clients and {proxies} mappings");
            Ok(())
        }
    }
}
```

- In-process virtual channels are also supported via `serve(listener, false)` or `serve_pool` + `VirtualPool::attach`.

## License

MIT. See the included LICENSE file.

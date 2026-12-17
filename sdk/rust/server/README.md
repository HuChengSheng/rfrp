# rfrp-server

[简体中文](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server/README_zh.md) · [API reference](https://docs.rs/rfrp-server) · [Examples](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server/examples) · [Repository](https://github.com/HuChengSheng/rfrp)

Use this crate to accept tunnel clients inside a Rust application. The host owns the Tokio runtime, the serving future and shutdown signals. Add only `rfrp-server` for a gateway. Cargo also resolves `rfrp-client` with its default features disabled to share the in-process channel types. The client engine is compiled only when you enable it.

## Add the SDK

Use Rust 1.97.1 or a compatible toolchain, a C/C++ compiler, CMake and Perl. For a local checkout, use `rfrp-server = { path = "/path/to/rfrp/sdk/rust/server" }`. To use [rfrp-server from crates.io](https://crates.io/crates/rfrp-server), add these dependencies to your application's Cargo.toml.

```toml
[dependencies]
rfrp-server = "0.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## Run a local tunnel

Use the frp configuration format with TLS and a nonempty token or OIDC. Native quick-start configuration files use a different protocol. The example forwards gateway port 6000 to a service on the client's loopback port 8080.

1. In a clean checkout, follow the [loopback setup](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#try-it-on-one-machine) to generate `frp.token`, `gateway.crt` and `gateway.key` in a private working directory. Keep the private key on the gateway. Use a local test service on port 8080.
2. Run both examples from the repository root in separate terminals with the three test files in that working directory. Start the [server](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server) first, then the [client](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client). This command runs the gateway example.

```sh
cargo run -p rfrp-server --example server -- sdk/rust/server/examples/frps.toml
```

3. Open `http://127.0.0.1:6000/` if the backend serves HTTP. Stop the client with Ctrl+C before stopping the gateway.

## frps.toml

The sample in [examples/frps.toml](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server/examples/frps.toml) uses relative paths. Run your own program from the directory containing the credentials, or set absolute paths. For a network deployment, adjust the gateway address, certificate name and access controls.

```toml
bindAddr = "127.0.0.1"
bindPort = 7000
proxyBindAddr = "127.0.0.1"
allowPorts = [{ single = 6000 }]
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
transport.tls.force = true
transport.tls.certFile = "gateway.crt"
transport.tls.keyFile = "gateway.key"
```

## Embed the gateway

Copy this example into `src/main.rs` and put `frps.toml` in your working directory, or pass its path as the first argument.

```rust
use rfrp_server::Gateway;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os().nth(1).unwrap_or_else(|| "frps.toml".into());
    let gateway = Gateway::load_frp(path).await?;
    let observer = gateway.observer();
    tokio::select! {
        result = gateway.serve_network() => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            println!("Gateway status: {}", observer.query("status", 0)?);
            Ok(())
        }
    }
}
```

## Lifecycle and troubleshooting

- `Gateway::load_frp` loads settings. Poll `serve_network()` to listen. A bind error usually means a configured port is already in use. Dropping the future stops the gateway.
- Get an `Observer` before starting the gateway. Use `query("status", 0)` for a snapshot. For paginated results use `live("clients", None)`, then supply the returned cursor. Restart pagination if the list changes.
- `serve(listener, false)` accepts one in-process identity. For multiple identities, poll `serve_pool` before awaiting `VirtualPool::attach`. Retain the lease until shutdown. Dropping it revokes the connectors.
- Keep SSH, HTTP management, metrics listeners and Prometheus disabled. For login failures, check the token, TLS trust and server name. For rejected mappings, check `allowPorts` and existing listeners.

## License

MIT. See the included LICENSE file.

# rfrp-client

[简体中文](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client/README_zh.md) · [API reference](https://docs.rs/rfrp-client) · [Examples](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client/examples) · [Repository](https://github.com/HuChengSheng/rfrp)

Use this crate to connect services from a Rust application to a gateway. The host owns the Tokio runtime and shutdown signals. The client runs its reconnect worker in the background. You can use a network gateway without depending on the server SDK.

## Add the SDK

Use Rust 1.97.1 or a compatible toolchain, a C/C++ compiler, CMake and Perl. For a local checkout, use `rfrp-client = { path = "/path/to/rfrp/sdk/rust/client" }`. To use [rfrp-client from crates.io](https://crates.io/crates/rfrp-client), add these dependencies to your application's Cargo.toml. Keep the default `client` feature enabled to use `Client`.

```toml
[dependencies]
rfrp-client = "0.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## Run a local tunnel

Use the frp configuration format with TLS and a nonempty token or OIDC. Native quick-start configuration files use a different protocol. The example forwards gateway port 6000 to a service on the client's loopback port 8080.

1. In a clean checkout, follow the [loopback setup](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp.md#try-it-on-one-machine) to generate `frp.token`, `gateway.crt` and `gateway.key` in a private working directory. Keep the private key on the gateway. Use a local test service on port 8080.
2. Run both examples from the repository root in separate terminals with the three test files in that working directory. Start the [server](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server) first, then the [client](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client). This command runs the client example.

```sh
cargo run -p rfrp-client --example client -- sdk/rust/client/examples/frpc.toml
```

3. Open `http://127.0.0.1:6000/` if the backend serves HTTP. Stop the client with Ctrl+C before stopping the gateway.

## frpc.toml

The sample in [examples/frpc.toml](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client/examples/frpc.toml) uses relative paths. Run your own program from the directory containing the credentials, or set absolute paths. For a network deployment, adjust the gateway address, certificate name and access controls.

```toml
serverAddr = "127.0.0.1"
serverPort = 7000
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
transport.tls.enable = true
transport.tls.trustedCaFile = "gateway.crt"
transport.tls.serverName = "localhost"
transport.wireProtocol = "v2"

[[proxies]]
name = "web"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = 6000
```

## Embed the client

Copy this example into `src/main.rs` and put `frpc.toml` in your working directory, or pass its path as the first argument.

```rust
use rfrp_client::Client;
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os().nth(1).unwrap_or_else(|| "frpc.toml".into());
    let mut client = Client::start_frp(path).await?;
    tokio::time::timeout(Duration::from_secs(15), client.wait_applied(1)).await??;
    println!("Local revision {} applied", client.revision());
    println!("Proxy status: {}", client.status());
    tokio::signal::ctrl_c().await?;
    let outcome = client.drain(Duration::from_secs(5)).await?;
    println!("Client shutdown: {outcome:?}");
    Ok(())
}
```

## Lifecycle and troubleshooting

- Keep the `Client` handle alive. Dropping it cancels the session. `close().await` waits for the worker. `drain(grace).await` withdraws routes, waits for assigned streams and returns `Drained`, `TimedOut` or `Disconnected`.
- `wait_applied(1)` confirms local application of the initial snapshot. Registration is asynchronous. Inspect `status()` for rejected mappings and `control_session()` for authentication and reconnect failures. If the listener works but requests fail, check the local service on port 8080.
- `update(path)` reloads routes. `replace_routes(proxies, visitors)` replaces the route set in memory. Wait for the returned revision. Restart the client for changes to authentication or transport settings.
- For in-process peers, pass a matching virtual connector to `start_virtual`. Keep TLS verification enabled. If verification fails, check the trusted CA, hostname and certificate validity. Leave administration, metrics, Store and VirtualNet disabled.

## License

MIT. See the included LICENSE file.

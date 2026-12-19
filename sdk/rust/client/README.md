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

## Native client

Use a local path dependency for the new `NativeClient` API. Supply an existing native `rfrpc.toml`. Your Tokio runtime owns the worker. No CLI or management listener is started. Use `status()` to check registration. If `local_reload` is enabled, preview with `reload(true, None)` and apply with `reload(false, Some(id))`.

Call `service.health().await` to include the current gateway’s routing decisions in `services[i].route_health.state`. A successful gateway response includes `routes_revision`. An unavailable query returns `unavailable` without probing the application. The ordinary `status()` call stays local.

In current source builds, set `auth.name` to select a named tunnel account and set its credential in `[auth]`. Omit the name to request global access. `client_id` identifies the running instance. Restart the embedded client when changing its account or credentials. The SDK disables external credential commands.

To add, remove or replace local PTCP and PUDP listeners online, set `local_reload = true` and `dynamic_services = true` before startup. Review `access_changes` in the preview. Applying verifies access with the gateway and closes existing connections on removed or replaced listeners.

Enable `local_reload = true`, `dynamic_services = true` and `store_file = "routes.store"` at the top of the client configuration. Read saved entries and the revision with `service.store()?`. Build a `StoreEdit::Add`, `StoreEdit::Set` or `StoreEdit::Remove` using `StoreEntry::Service` or `StoreEntry::Access` as needed. Preview with `service.edit_store(change, Some(revision), true).await?`. Pass `false` as the last argument to apply. Provide a writable Store directory.

In native mode, omitting `transport.compression` selects `auto`. When constructing `StoreEntry::Service`, pass `compression: None` to inherit the client default. Set `compression: Some(Compression::Auto)` to keep automatic compression even if the client default later changes to `off`. Use `Some(Compression::Off)` for sensitive traffic that mixes secrets with external input. The access client's transport setting controls direct connections. See [compression and reload behavior](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#compression).

Control and work connections default to TLS 1.3 even for HTTP services. Plaintext requires explicit `transport.encryption = "off"` and separate SCRAM credentials on both peers. Only use it on an independently protected network.

With current source builds, set `protocol = "quic"` under `[transport]` on both peers and allow UDP on the gateway port (7443 by default). QUIC always uses TLS 1.3 and independent bidirectional streams. Plaintext SCRAM is available only over TCP.

```rust
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
let service = rfrp_client::NativeClient::start("rfrpc.toml").await?;
tokio::signal::ctrl_c().await?;
service.close().await?;
Ok(())
}
```

## Run a local tunnel in frp mode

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

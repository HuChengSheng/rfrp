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

## Native gateway

The current source also supports [SSH reverse forwarding](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#ssh-reverse-forwarding). An explicit `[ssh]` table starts a separate public-key-only listener with `serve_network()`. Omit the table to keep SSH disabled. Dropping the serving future stops both listeners.

Use a local path dependency for the new `NativeGateway` API. Supply an existing native `rfrps.toml` and omit `[web]` or set `web.enabled = false`. The host owns the serving future. Dropping it stops the listener. Use `observer()` for in-process queries.

Obtain `let policy = gateway.private_policy();` before calling `serve_network()`. Edit `[[private_services]]` in the original file, call `policy.preview().await?` and review the changes. Pass the returned `previewId` string to `policy.apply(id).await?`. Use `policy.summary()` for the revision and rule count. The read-only `observer()` has no reload authority.

For native tunnel accounts, obtain `Some(Users)` from `gateway.users()` before `serve_network()`. Standalone device grants have no account handle. Use `users.list()` to view account names, authentication methods and effective ports. `users.summary()` returns the revision, enabled count and disabled count. To revoke `office`, replace its `[auth.users.office]` settings with `enabled = false` in the original file. Inspect `users.preview().await?` and pass its `previewId` to `users.apply(id).await?`. Revocation disconnects every session of that account. The host cannot execute credential commands.

Obtain `SharedRoutes` with `gateway.shared_routes()` before calling `serve_network()`. Edit `[[routes]]` on existing listeners, review `routes.preview().await?` and pass its `previewId` string to `routes.apply(id).await?`. Use `routes.summary()` for the active revision and rule count. New requests on persistent HTTP connections use the updated routes.

Call `gateway.site_certificates()` before `serve_network()` to obtain a site certificate handle. It returns `None` when the gateway terminates neither HTTPS nor secure TCPMUX. After deploying the new files, call `sites.preview().await?`, review `changes` and pass the returned `previewId` to `sites.apply(id).await?`. Use `sites.snapshot()` to inspect the active revision and certificate digests.

The native gateway follows each client's [compression policy](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration.md#compression). Keep `transport.compression` out of `rfrps.toml`. A private relay applies each endpoint's policy to its own link. Direct traffic uses the access client's policy in both directions.

Control and work connections default to TLS 1.3 even for HTTP services. Plaintext requires explicit `transport.encryption = "off"` and separate SCRAM credentials on both peers. Only use it on an independently protected network.

With current source builds, set `protocol = "quic"` under `[transport]` on both peers and allow UDP on the gateway port (7443 by default). QUIC always uses TLS 1.3 and independent bidirectional streams. Plaintext SCRAM is available only over TCP.

```rust
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
let gateway = rfrp_server::NativeGateway::load("rfrps.toml").await?;
let observer = gateway.observer();
tokio::select! {
    result = gateway.serve_network() => result?,
    stop = tokio::signal::ctrl_c() => stop?,
}
Ok(())
}
```

## Run a local tunnel in frp mode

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

# rfrp-client

[简体中文](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/README_zh.md) · [Published API](https://docs.rs/rfrp-client/0.3.0/rfrp_client/) · [Examples](https://github.com/HuChengSheng/rfrp/tree/v0.3.0/sdk/rust/client/examples) · [Repository](https://github.com/HuChengSheng/rfrp)

Forward local services through a gateway from your Tokio application. Only the client SDK is needed on this side. Your host supplies the Tokio runtime and handles shutdown. Both modes read trusted, existing configuration files. The SDK disables external credential commands.

| Mode | Entry point | Peer |
|---|---|---|
| Native | `NativeClient::start` | Use a v0.3.0 peer with the published 0.3.0 crate. Pair a local build with the same source revision. |
| frp | `Client::start_frp` | Official frp v0.72.0 or rfrp in frp mode. |

## Add the SDK

The examples use Rust 1.97.1, a C/C++ compiler, CMake and Perl. For the [published package](https://crates.io/crates/rfrp-client/0.3.0), add the following to your application’s `Cargo.toml`. Keep the published crate’s default `client` feature enabled for the client engine.

```toml
[dependencies]
rfrp-client = "0.3.0"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

The v0.3.0 SDK supports both modes directly. The v0.1.1 SDK exposed only the frp API. If you use the native protocol, upgrade the client and gateway together. Native v0.3.0 cannot connect to v0.2.0 or v0.1.1.

The examples below run from a [v0.3.0 source checkout](https://github.com/HuChengSheng/rfrp/tree/v0.3.0). For local development you can replace the crate version with `rfrp-client = { path = "/path/to/rfrp/sdk/rust/client" }` and adjust the path.

## Run the native demo

The [client example](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.rs) and [server example](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/examples/native_server.rs) forward TCP from `127.0.0.1:6000` to `127.0.0.1:8080`. The [gateway configuration](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/examples/native_server.toml) allows only port 6000. The [client configuration](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.toml) authenticates as `demo` and uses `demo-laptop` as its instance ID.

From the repository root, use a POSIX shell with OpenSSL and Python 3. These commands assume Cargo’s default target directory. They create a private directory, print its path and serve just the `www` subdirectory. Skip the Python command if an HTTP service is already listening on port 8080.

```sh
(
set -e
cargo build --locked -p rfrp-client -p rfrp-server --examples
umask 077
demo=$(mktemp -d)
ln -s "$PWD/target/debug/examples/native_server" "$PWD/target/debug/examples/native_client" "$demo/"
cp sdk/rust/server/examples/native_server.toml sdk/rust/client/examples/native_client.toml "$demo/"
cd "$demo"
openssl rand -hex 32 > native.key
mkdir www
printf 'hello from the SDK\n' > www/index.html
pwd
python3 -m http.server 8080 --bind 127.0.0.1 --directory www
)
```

Open three more terminals and change to the directory printed by `pwd` in each.

1. Run `./native_server`. The control listener uses TCP 7443.
2. Run `./native_client`. Wait for `web :6000 running`.
3. Run `curl --noproxy '*' http://127.0.0.1:6000/`. The sample page returns `hello from the SDK`.

Stop the client, gateway and HTTP service with Ctrl+C. Both examples accept a configuration path as their first argument. Native `token_file` paths are relative to the configuration file. Keep `native.key` private.

The example uses TLS 1.3 and automatic certificates. Keep tunnel encryption enabled even for an HTTP backend. To change protocols, set `transport.protocol` to `tcp`, `websocket`, `wss` or `quic` on both ends. Allow the gateway UDP port for QUIC. See [native configuration](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration.md).

## Native client lifecycle

Prepare a configuration file before calling [`NativeClient::start(path).await?`](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.rs). Keep the returned handle and use the methods below to inspect and manage the client. Handle Ctrl+C and shutdown in your application.

| Task | Host API |
|---|---|
| Check registration | `client.status()` reads local state. Check `phase == "online"` and the desired service’s `status == "running"`. A suspended mapping can indicate a port outside the account’s allowance. |
| Diagnose disconnects | Check `services[].work` in `client.status()`. Look at `failed` for forwarding errors and `policy_closed` for policy changes. v0.3.0 also reports `reset` for visitor or backend resets. Earlier SDKs may omit it. |
| Check routing | `client.health().await` also requests the gateway’s route decisions. Read `services[i].route_health.state` and, if present, `routes_revision`. An unavailable query does not establish backend health. |
| Reload | Enable `local_reload = true` at startup. Edit the original file, review `client.reload(true, None).await?` and pass the returned `preview_id` string to `client.reload(false, Some(id)).await?`. Recreate the client to change its account or startup credentials. |
| Save a mapping | Enable `local_reload`, `dynamic_services` and `store_file = "routes.store"` in a writable directory. Read `revision` from `client.store()?`. Preview with `client.edit_store(change, Some(revision), true).await?`. Submit the same edit again with `false` to apply. |
| Stop | `client.close().await?` cancels reconnects and joins the worker. Dropping the handle cancels it without waiting. |

Use `StoreEdit::Add` or `StoreEdit::Set` with a `StoreEntry::Service` or `StoreEntry::Access`, and `StoreEdit::Remove` with a name. Dynamic PTCP and PUDP listener changes appear under `access_changes`. Removing or replacing a listener closes its active connections.

Omitting `transport.compression` selects `auto`. A service with `compression: None` inherits that default. `Some(Compression::Auto)` keeps automatic compression if the default changes. Choose `Some(Compression::Off)` for services mixing secrets with untrusted input. See [compression](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration.md#compression) and [reload settings](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration.md#reload).

## Run the frp demo

Stop the native pair first to free port 6000. Keep the HTTP service on port 8080 running or start it again. From the repository root, prepare a separate working directory with the [frp loopback credentials](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/frp.md#try-it-on-one-machine).

```sh
(
set -e
cargo build --locked -p rfrp-client -p rfrp-server --examples
umask 077
demo=$(mktemp -d)
ln -s "$PWD/target/debug/examples/server" "$PWD/target/debug/examples/client" "$demo/"
cp sdk/rust/server/examples/frps.toml sdk/rust/client/examples/frpc.toml "$demo/"
cd "$demo"
openssl rand -hex 32 > frp.token
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 \
  -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost" \
  -addext "basicConstraints=CA:FALSE" -keyout gateway.key -out gateway.crt
pwd
)
```

In separate terminals, change to the new directory printed by `pwd`. Run `./server` first and `http_proxy= ./client` second to bypass any outbound HTTP proxy for this loopback test. The control port is 7000. Verify the same URL on port 6000. Stop the client before stopping the gateway.

Both hosts require TLS. Authenticate with a nonempty token or OIDC. The client must verify the gateway with a trusted CA or system roots. The local sample trusts `gateway.crt` for `localhost`. Keep `gateway.key` on the gateway. Relative frp credential paths resolve from the process working directory.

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

Copy this into `src/main.rs` and supply `frpc.toml` in the working directory, or pass the configuration path as the first argument.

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

- `wait_applied(1)` confirms local application of the initial routes. Registration is asynchronous. Check `status()` for rejected mappings and `control_session()` for login or reconnect errors.
- `update(path)` allows changes to `proxies`, `visitors`, `includes` and `start`. `replace_routes(proxies, visitors)` replaces all routes in memory. Pass the returned revision to `wait_applied`.
- `drain(grace)` withdraws routes and waits for assigned streams. The outcome is `Drained`, `TimedOut` or `Disconnected`. Use `close()` for immediate cancellation and wait for the worker.
- For `start_virtual`, match the connector's user and client ID. Select TCP, keep TLS verification enabled and omit proxy and source IP settings. Disable `rfrpLocalStatus`, `webServer`, `metricsServer`, Store and VirtualNet for embedded frp clients.

## License

MIT. See the included LICENSE file.

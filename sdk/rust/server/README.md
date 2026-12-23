# rfrp-server

[简体中文](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/README_zh.md) · [Published API](https://docs.rs/rfrp-server/0.3.0/rfrp_server/) · [Examples](https://github.com/HuChengSheng/rfrp/tree/v0.3.0/sdk/rust/server/examples) · [Repository](https://github.com/HuChengSheng/rfrp)

Accept tunnels and publish mapped ports in a Tokio application. A network gateway only needs the server SDK. Your host supplies the Tokio runtime and handles shutdown. Both modes read trusted, existing configuration files. The SDK disables external credential commands.

| Mode | Entry point | Peer |
|---|---|---|
| Native | `NativeGateway::load` | Use a v0.3.0 peer with the published 0.3.0 crate. Pair a local build with the same source revision. |
| frp | `Gateway::load_frp` | Official frp v0.72.0 or rfrp in frp mode. |

## Add the SDK

The examples use Rust 1.97.1, a C/C++ compiler, CMake and Perl. For the [published package](https://crates.io/crates/rfrp-server/0.3.0), add the following to your application’s `Cargo.toml`. The published server package depends on the matching client crate with default features disabled to share virtual channel types.

```toml
[dependencies]
rfrp-server = "0.3.0"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

The v0.3.0 SDK supports both modes directly. The v0.1.1 SDK exposed only the frp API. If you use the native protocol, upgrade the client and gateway together. Native v0.3.0 cannot connect to v0.2.0 or v0.1.1.

The examples below run from a [v0.3.0 source checkout](https://github.com/HuChengSheng/rfrp/tree/v0.3.0). For local development you can replace the crate version with `rfrp-server = { path = "/path/to/rfrp/sdk/rust/server" }` and adjust the path.

## Run the native demo

The [server example](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/examples/native_server.rs) and [client example](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.rs) forward TCP from `127.0.0.1:6000` to `127.0.0.1:8080`. The [gateway configuration](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/examples/native_server.toml) allows only port 6000. The [client configuration](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.toml) authenticates as `demo` and uses `demo-laptop` as its instance ID.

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

## Native gateway lifecycle

1. Call [`NativeGateway::load(path).await?`](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/examples/native_server.rs) to load an existing gateway file.
2. Save the query and reload handles you need from the table below before calling `serve_network()`.
3. Run the future returned by `serve_network()` to start listening. Handle shutdown in your application and drop the future to stop the gateway.

Omit `[web]` and `[metrics]` or set both `enabled` flags to `false`. The SDK starts no dashboard, metrics listener or CLI. An optional [SSH listener](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration.md#ssh-reverse-forwarding) accepts public keys only. Leave out `[ssh]` to disable it.

| Handle | Use |
|---|---|
| `gateway.observer()` | Call `query("status", 0)` for totals. `native_traffic` accumulates bytes since startup. v0.3.0 counts closed streams. Later builds also include open streams. Do not add live connection bytes again. Start with `live("clients", None)` and pass `next_cursor` back unchanged. Restart pagination on a stale cursor. |
| `gateway.users()` | Returns `Some(Users)` for account-based configurations. `summary()` returns the revision, enabled count and disabled count. `list()` shows authentication methods and effective port permissions. Independent grants have no account handle. |
| `gateway.private_policy()` | Reload `[[private_services]]` and revoke access for affected transfers. |
| `gateway.shared_routes()` | Change `[[routes]]` on existing listeners. New HTTP requests on persistent connections use the updated routes. |
| `gateway.site_certificates()` | Rotate gateway-terminated HTTPS and secure TCPMUX site certificates. Returns `None` without such routes. Use `snapshot()` for the active certificates. |

Keep reload handles with the trusted host. Edit the original files, call the appropriate handle’s `preview().await?` and review the result. Pass the returned `previewId` as `&str` to `apply(id).await?`. A rejected preview ID requires a fresh review. For example, replacing the contents of `[auth.users.demo]` with `enabled = false` and applying the account change disconnects every session of that account.

Each client selects its [compression policy](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration.md#compression). Leave `transport.compression` out of the gateway configuration. A private relay applies each endpoint’s policy to its own link. Direct PTCP uses the access client’s policy in both directions.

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

Copy this into `src/main.rs` and supply `frps.toml` in the working directory, or pass the configuration path as the first argument.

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

- `Gateway::load_frp` validates settings. Poll `serve_network()` for network clients. Obtain an `Observer` first. Dropping the serving future stops the gateway.
- `serve(listener, false)` accepts one virtual identity. To use multiple identities, poll `serve_pool` before awaiting `VirtualPool::attach`. Hold each `VirtualLease` until shutdown. Dropping a lease revokes its connectors.
- A virtual-only gateway leaves the network control listener closed and requires KCP and QUIC bind ports to be disabled. Mapped services can still open real ports.
- Keep the frp SSH gateway, HTTP management, metrics and Prometheus disabled. For rejected mappings, check `allowPorts` and other listeners.

## License

MIT. See the included LICENSE file.

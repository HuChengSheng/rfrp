# rfrp examples

[Overview](../../README.md) · [简体中文](README_zh.md) · [Usage guide](../usage.md) · [Configuration](../configuration.md)

This directory contains ready-to-copy templates organized by use case. Copy any template into a separate private working directory before generating keys or certificates, and run one example at a time since templates reuse ports such as `6000` and `7443`.

## Examples by scenario

| Scenario | Files | Guide |
|---|---|---|
| Basic TCP / UDP port mapping | [rfrps.toml](rfrps.toml) · [rfrpc.toml](rfrpc.toml) | [Run the sample pair](../configuration.md#run-the-sample-pair) |
| Docker Compose deployment | [Single host](docker/compose.yaml) · [Gateway](docker/compose.gateway.yaml) · [Client](docker/compose.client.yaml) | [Docker deployment guide](../docker.md) |
| TCP + UDP on the same port | [gateway.toml](dual/gateway.toml) · [client.toml](dual/client.toml) · [demo.py](dual/demo.py) | [Run a local demo](#run-a-local-demo) |
| HTTP hostname routing & includes | [Gateway](split/gateway.toml) · [Client](split/client.toml) · [Route](split/rules/http.toml) · [Site](split/rules/site.toml) · [HTTP bridge](split/rules/bridge.toml) | [Shared HTTP/HTTPS ports](../configuration.md#shared-http-and-https-ports) · [Includes & env vars](../configuration.md#configuration-fragments-and-environment-variables) |
| Multi-client accounts (Token + mTLS) | [rfrps.toml](accounts/rfrps.toml) · [office.toml](accounts/office.toml) · [home.toml](accounts/home.toml) | [Tunnel accounts](../configuration.md#tunnel-accounts) · [Mixed auth](../configuration.md#mixed-token-and-mtls-example) |
| Device certificate grants (mTLS) | [rfrps.toml](mtls/rfrps.toml) · [rfrpc.toml](mtls/rfrpc.toml) | [Device grants](../configuration.md#device-grants) |
| OIDC authentication | [rfrps.toml](oidc/rfrps.toml) · [rfrpc.toml](oidc/rfrpc.toml) | [Native OIDC](../configuration.md#native-oidc-and-credential-helpers) |
| Private services (no public port) | [gateway.toml](private/gateway.toml) · [provider.toml](private/provider.toml) · [access.toml](private/access.toml) | [Private TCP & UDP](../configuration.md#private-tcp-and-udp) |
| Virtual network (Linux TUN) | [gateway.toml](vnet/gateway.toml) · [provider.toml](vnet/provider.toml) · [access.toml](vnet/access.toml) | [Virtual network](../configuration.md#virtual-network) |
| Standard OpenSSH `ssh -R` forwarding | [gateway.toml](ssh/gateway.toml) · [routes.toml](ssh/routes.toml) · [access.toml](ssh/access.toml) | [SSH reverse forwarding](../configuration.md#ssh-reverse-forwarding) |
| Official frp interop (`--mode frp`) | [frps.toml](frp/frps.toml) · [frpc.toml](frp/frpc.toml) | [frp compatibility](../frp.md#try-it-on-one-machine) · [More proxy examples](../frp-examples.md) |
| Linux systemd service | [rfrp@.service](rfrp@.service) | [Run under systemd](../usage.md#run-as-a-linux-service) |
| Embed in Rust applications | [Client examples](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/client/examples) · [Server examples](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/server/examples) | [Client SDK guide](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README.md) |

## Run a local demo

With Python 3.9+ (no third-party packages needed), `demo.py` generates temporary credentials on `127.0.0.1`, starts local backends plus `rfrps` and `rfrpc`, verifies **TCP forwarding, UDP echo, and live Store mapping updates**, and cleans up automatically.

**From a release archive.** Change to the directory containing the extracted [v0.3.1 binaries](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1). Archives omit `docs/`, so fetch the matching examples first.

```sh
git clone --depth 1 --branch v0.3.1 https://github.com/HuChengSheng/rfrp.git rfrp-examples
python3 rfrp-examples/docs/examples/dual/demo.py --bin-dir .
```

**From source.** After [building the binaries](../usage.md#build-from-source), run this from the repository root.

```sh
python3 docs/examples/dual/demo.py --bin-dir target/release
```

> On Windows, replace `python3` with `py -3`. Make sure loopback TCP ports `7443 / 6000 / 6001 / 8080` and UDP `6000 / 8080` are free. `Demo complete` confirms that all checks passed.

## Try the starter config pair manually

Start at the repository root. For a release archive, first enter the cloned `rfrp-examples` directory. Put `rfrps`, `rfrpc` and OpenSSL on your `PATH`. The commands below create a private directory outside the checkout.

```sh
umask 077
mkdir -m 700 ../rfrp-local && cp docs/examples/rfrps.toml docs/examples/rfrpc.toml ../rfrp-local/ && cd ../rfrp-local || exit 1
openssl rand -base64 32 > connection.key
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

Use separate terminals in `rfrp-local` for the test app, gateway and client. Check the response in a fourth terminal. Serve only `public/` to keep credentials private.

```sh
# Terminal 1
mkdir public && printf 'Hello through rfrp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
```

```sh
# Terminal 2
rfrps -c rfrps.toml
```

```sh
# Terminal 3
rfrpc -c rfrpc.toml
```

```sh
# Terminal 4
curl -fsS http://127.0.0.1:6000/
```

For [two hosts](../configuration.md#run-the-example-on-two-hosts), bind gateway `listen` to a local IP and port, and set `proxy_bind` to a local IP. The client’s `server` accepts a DNS name or IP with the gateway port.

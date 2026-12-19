# rfrp examples

[Overview](../../README.md) · [简体中文](README_zh.md) · [Build](../usage.md#build-from-source) · [Configuration](../configuration.md)

**Native examples for v0.2.0**  Use the release binaries or build both programs from the same source revision. The native protocol in v0.1.1 is incompatible with v0.2.0. Upgrade both peers together before running these examples. [frp mode](../frp.md) has its own configuration. Keep generated keys and writable state in a private working directory outside this tree.

## Run a local demo

Use Python 3.9 or newer. The demo needs no third-party packages, external servers or persistent credentials. From the extracted release directory containing `rfrps`, `rfrpc` and `docs/`, run the following command.

```sh
python3 docs/examples/dual/demo.py --bin-dir .
```

On Windows, use `py -3 docs/examples/dual/demo.py --bin-dir .`. For a [source build](../usage.md#build-from-source), run the command from the repository root with `--bin-dir target/release`. For binaries exported by Docker, use `--bin-dir out` on a matching Linux system.

| Step | What to check |
|---|---|
| 1. Connect | The [gateway](dual/gateway.toml) accepts only `office`. The [client](dual/client.toml) uses the ID `workstation-01`. Look for `TLS=true` and `MUX=true` in the session table. |
| 2. Send traffic | TCP 6000 reaches the HTTP server on 8080. UDP 6000 reaches an echo service on UDP 8080. The script compares the exact bytes returned on both paths. |
| 3. Edit live mappings | The client uses Store to add TCP 6001, verifies another request, removes 6001 and checks that the original mappings remain. |
| 4. Stop | `Demo complete` confirms that the temporary processes have stopped and the private directory has been removed. |

The [script](dual/demo.py) uses IPv4 loopback only. It needs free TCP ports 7443, 6000, 6001 and 8080, plus UDP 6000 and 8080. Stop any conflicting examples first. The script leaves your working configuration alone.

### Inspect the demo manually

For an interactive session, copy `dual/gateway.toml` and `dual/client.toml` into a new private directory. In that directory, run these commands in a POSIX shell with OpenSSL and both binaries on your `PATH`. This setup keeps its key and Store on disk. The client needs write access to the directory.

```sh
umask 077
set -C
openssl rand -base64 32 > office.key
rfrps verify -c gateway.toml
rfrpc verify -c client.toml
```

Start the gateway with `rfrps -c gateway.toml` and the client with `rfrpc -c client.toml` in separate terminals. Use the HTTP backend in the [sample pair](../configuration.md#run-the-sample-pair) on port 8080. Run the commands below in a third terminal. For UDP, use the [echo example](../configuration.md#private-tcp-and-udp) with destination port **6000** in place of 16000.

```sh
rfrps usr office
rfrps proxy -u office --comp
rfrpc -c client.toml st -n web -j
curl -fsS http://127.0.0.1:6000/
# Start with an empty Store. The file is separate from client.toml.
rfrpc store add extra 6001:8080 --if-revision 0 -c client.toml
curl -fsS http://127.0.0.1:6001/
rfrpc store rm extra --if-revision 1 -c client.toml
rfrpc store ls -c client.toml -j
```

For a repeat run, inspect `revision` in the last command and adjust both revision numbers before making changes. Stop the client with `rfrpc stop -c client.toml`. Press Ctrl+C in the gateway and backend terminals.

## Choose a configuration

| Goal | Files | Instructions |
|---|---|---|
| One TCP mapping | [rfrps.toml](rfrps.toml) · [rfrpc.toml](rfrpc.toml) | [Create a key and test HTTP](../configuration.md#run-the-sample-pair) |
| Share an HTTP port by hostname | [Gateway](split/gateway.toml) · [Client](split/client.toml) · [Route](split/rules/http.toml) · [Service](split/rules/site.toml) | [Includes and environment variables](../configuration.md#configuration-fragments-and-environment-variables) |
| Token and mTLS on one listener | [Gateway](accounts/rfrps.toml) · [Office](accounts/office.toml) · [Home](accounts/home.toml) | [Mixed authentication](../configuration.md#mixed-token-and-mtls-example) |
| Certificate-based device grants | [Gateway](mtls/rfrps.toml) · [Client](mtls/rfrpc.toml) | [Issue certificates](../configuration.md#device-grants) |
| OIDC with your identity provider | [Gateway](oidc/rfrps.toml) · [Client](oidc/rfrpc.toml) | [Issuer, audience and token source](../configuration.md#native-oidc-and-credential-helpers) |
| Private TCP and UDP | [Gateway](private/gateway.toml) · [Provider](private/provider.toml) · [Access](private/access.toml) | [No public service port](../configuration.md#private-tcp-and-udp) |
| Virtual network | [Gateway](vnet/gateway.toml) · [Provider](vnet/provider.toml) · [Access](vnet/access.toml) | [TUN requirements](../configuration.md#virtual-network) |
| SSH reverse forwarding | [Gateway](ssh/gateway.toml) · [Routes](ssh/routes.toml) · [Access](ssh/access.toml) | [OpenSSH and public keys](../configuration.md#ssh-reverse-forwarding) |
| Docker Compose | [One host](docker/compose.yaml) · [Gateway](docker/compose.gateway.yaml) · [Client](docker/compose.client.yaml) | [Images and volumes](../docker.md) |
| Replace one frp endpoint | [frps.toml](frp/frps.toml) · [frpc.toml](frp/frpc.toml) | [frp v0.72.0 and TLS](../frp.md#try-it-on-one-machine) |
| Embed the client or gateway in Rust | [Client](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client/examples) · [Server](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server/examples) | [Run native and frp examples](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README.md) |

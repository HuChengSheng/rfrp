# rfrp examples

[Overview](../../README.md) · [简体中文](README_zh.md) · [Build](../usage.md#build-from-source) · [Configuration](../configuration.md)

Use the [v0.3.0 release archive](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.0) for your platform. Native v0.3.0 cannot connect to v0.2.0 or v0.1.1. [Upgrade both endpoints together](../usage.md#upgrade-and-rollback). [frp mode](../frp.md) has its own configuration. Keep generated keys and writable state in a private working directory outside this tree.

## Run a local demo

Use Python 3.9 or newer. The demo needs no third-party packages, external servers or persistent credentials. From the directory containing the extracted `rfrps` and `rfrpc`, fetch the examples for your version and run the demo.

```sh
git clone --depth 1 --branch v0.3.0 https://github.com/HuChengSheng/rfrp.git rfrp-examples
python3 rfrp-examples/docs/examples/dual/demo.py --bin-dir .
```

On Windows, replace `python3` with `py -3`. For a [source build](../usage.md#build-from-source), run `python3 docs/examples/dual/demo.py --bin-dir target/release` from the repository root. For binaries exported by Docker, use `--bin-dir out` on a matching Linux system.

| Step | What to check |
|---|---|
| 1. Connect | The [gateway](dual/gateway.toml) allows only the `office` account. The [client](dual/client.toml) ID is `workstation-01`. Look for `true` in the `TLS` and `MUX` columns in the demo output. |
| 2. Forward traffic | TCP 6000 serves HTTP and UDP 6000 echoes datagrams. Both backends listen on local port 8080. |
| 3. Edit live mappings | The client uses Store to add TCP 6001, verifies another request, removes 6001 and checks that the original mappings remain. |
| 4. Stop | `Demo complete` confirms that the temporary processes have stopped and the private directory has been removed. |

The [script](dual/demo.py) uses IPv4 loopback only. It needs free TCP ports 7443, 6000, 6001 and 8080, plus UDP 6000 and 8080. Stop any conflicting examples first. The script leaves your working configuration alone.

### Inspect the demo manually

Copy `dual/gateway.toml` and `dual/client.toml` into a new private directory. Install OpenSSL and put both programs on `PATH`. The client needs write access to the directory to save mappings.

**Check the connection modes.** In v0.3.0, `web` uses dedicated connections and the UDP service uses multiplexing. Run `rfrps ts` and look for `WORK=mixed`.

Run these commands in a Unix-like shell from that directory.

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
| Reuse HTTP origin connections | Replace `rules/site.toml` in the [client](split/client.toml) with [`rules/bridge.toml`](split/rules/bridge.toml) | [HTTP bridges](../configuration.md#http-bridges) |
| Token and mTLS on one listener | [Gateway](accounts/rfrps.toml) · [Office](accounts/office.toml) · [Home](accounts/home.toml) | [Mixed authentication](../configuration.md#mixed-token-and-mtls-example) |
| Certificate-based device grants | [Gateway](mtls/rfrps.toml) · [Client](mtls/rfrpc.toml) | [Issue certificates](../configuration.md#device-grants) |
| OIDC with your identity provider | [Gateway](oidc/rfrps.toml) · [Client](oidc/rfrpc.toml) | [Issuer, audience and token source](../configuration.md#native-oidc-and-credential-helpers) |
| Private TCP and UDP | [Gateway](private/gateway.toml) · [Provider](private/provider.toml) · [Access](private/access.toml) | [No public service port](../configuration.md#private-tcp-and-udp) |
| Virtual network | [Gateway](vnet/gateway.toml) · [Provider](vnet/provider.toml) · [Access](vnet/access.toml) | [TUN requirements](../configuration.md#virtual-network) |
| SSH reverse forwarding | [Gateway](ssh/gateway.toml) · [Routes](ssh/routes.toml) · [Access](ssh/access.toml) | [OpenSSH and public keys](../configuration.md#ssh-reverse-forwarding) |
| Docker Compose | [One host](docker/compose.yaml) · [Gateway](docker/compose.gateway.yaml) · [Client](docker/compose.client.yaml) | [Images and volumes](../docker.md) |
| Replace one frp endpoint | [frps.toml](frp/frps.toml) · [frpc.toml](frp/frpc.toml) | [frp v0.72.0 and TLS](../frp.md#try-it-on-one-machine) · [More mappings](../frp-examples.md) |
| Embed the client or gateway in Rust | [Client](https://github.com/HuChengSheng/rfrp/tree/v0.3.0/sdk/rust/client/examples) · [Server](https://github.com/HuChengSheng/rfrp/tree/v0.3.0/sdk/rust/server/examples) | [Run the v0.3.0 SDK examples](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/README.md) |

# rfrp-server

[English](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/README.md) · [已发布 API](https://docs.rs/rfrp-server/0.3.1/rfrp_server/) · [示例](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/server/examples) · [项目主页](https://github.com/HuChengSheng/rfrp)

在 Tokio 应用中接收隧道连接并监听映射端口。网络网关应用只需依赖网关 SDK。宿主提供 Tokio 运行时并管理退出。两种模式都读取已有的可信配置文件，嵌入式宿主不能通过 SDK 执行外部凭据命令。

| 模式 | 入口 | 对端 |
|---|---|---|
| 原生 | `NativeGateway::load` | 已发布的 0.3.1 包与 v0.3.1 端点配对。本地源码构建请使用同一修订的对端。 |
| frp | `Gateway::load_frp` | 官方 frp v0.72.0 或运行兼容模式的 rfrp。 |

## 添加依赖

示例使用 Rust 1.97.1、C/C++ 编译器、CMake 和 Perl。从 [crates.io](https://crates.io/crates/rfrp-server/0.3.1) 安装时，在宿主的 `Cargo.toml` 中添加以下依赖。已发布的网关包依赖同版本客户端包以共享虚拟通道类型，默认不启用客户端引擎。

```toml
[dependencies]
rfrp-server = "0.3.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

v0.3.1 SDK 可直接使用两种模式。v0.1.1 SDK 仅提供 frp 兼容接口。原生模式下，v0.3.1 与 v0.2.0、v0.1.1 的端点无法互通，请同时升级客户端和网关。

以下示例使用 [v0.3.1 源码](https://github.com/HuChengSheng/rfrp/tree/v0.3.1)。本地开发时，也可以将依赖改为 `rfrp-server = { path = "/path/to/rfrp/sdk/rust/server" }` 并替换为实际路径。

## 运行原生示例

[客户端示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/examples/native_client.rs)和[网关示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/examples/native_server.rs)将 TCP 连接从 `127.0.0.1:6000` 转发到 `127.0.0.1:8080`。[网关配置](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/examples/native_server.toml)只允许映射 6000 端口。[客户端配置](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/examples/native_client.toml)使用 `demo` 账户认证，`demo-laptop` 是实例标识。

在仓库根目录使用类 Unix 终端，准备 OpenSSL、Python 3，并使用 Cargo 默认构建目录。以下命令创建私有目录并打印路径。HTTP 服务只公开 `www` 子目录。如果已有服务监听 8080 端口，可跳过最后一条命令。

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

另开三个终端，分别切换到 `pwd` 输出的目录。

1. 运行 `./native_server`。网关控制端口为 TCP 7443。
2. 运行 `./native_client`，等待出现 `web :6000 running`。
3. 运行 `curl --noproxy '*' http://127.0.0.1:6000/`。示例页面返回 `hello from the SDK`。

按 Ctrl+C 依次停止客户端、网关和 HTTP 服务。两端都可通过第一个参数指定配置文件路径。原生模式的 `token_file` 相对于配置文件所在目录解析。请妥善保管 `native.key`。

示例默认使用 TLS 1.3 和自动证书。即使后端使用 HTTP，也无需修改隧道加密选项。更换协议时，在两端的 `transport.protocol` 中设置相同的值，可选 `tcp`、`websocket`、`wss` 或 `quic`。使用 QUIC 时请放通网关 UDP 端口。见[原生配置](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/docs/configuration_zh.md)。

## 原生网关生命周期

1. 调用 [`NativeGateway::load(path).await?`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/examples/native_server.rs) 加载已有的网关配置。
2. 从下表选择需要的查询或重载句柄，在调用 `serve_network()` 前保存它们。
3. 在宿主程序中运行 `serve_network()` 返回的 Future 来启动监听。宿主程序负责处理退出信号。丢弃该 Future 即可停止网关。

省略 `[web]` 和 `[metrics]`，或将两处 `enabled` 均设为 `false`。SDK 不启动仪表盘、指标监听或 CLI。可选的 [SSH 监听](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/docs/configuration_zh.md#ssh-反向转发)仅接受公钥认证，省略 `[ssh]` 即可关闭。

| 句柄 | 用途 |
|---|---|
| `gateway.observer()` | 用 `query("status", 0)` 查看总数。`native_traffic` 从网关启动时累计。v0.3.0 只计入已结束的工作流，v0.3.1 已包含活动连接的流量，无需重复相加。用 `live("clients", None)` 查询第一页，后续原样传回 `next_cursor`。游标失效时重新查询第一页。 |
| `gateway.users()` | 使用账户配置时返回 `Some(Users)`。`summary()` 返回修订号、启用和禁用数量，`list()` 列出认证方式及有效端口。独立设备授权没有此句柄。 |
| `gateway.private_policy()` | 重载 `[[private_services]]`，撤销受影响的访问。 |
| `gateway.shared_routes()` | 更新已有监听端口的 `[[routes]]`。持久 HTTP 连接上的新请求也会使用新规则。 |
| `gateway.site_certificates()` | 轮换由网关终止 TLS 的 HTTPS 和安全 TCPMUX 站点证书。无此类路由时返回 `None`。用 `snapshot()` 查看当前证书。 |

只将重载句柄交给受信任的宿主。修改原文件，调用相应句柄的 `preview().await?` 并核对结果，再将返回的 `previewId` 以 `&str` 传给 `apply(id).await?`。预览编号失效时重新预览。比如将 `[auth.users.demo]` 表的内容替换为 `enabled = false`，应用账户变更后会断开该账户的所有会话。

[压缩策略](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/docs/configuration_zh.md#压缩)由客户端选择。网关配置中请省略 `transport.compression`。私有中转的每一段各自采用对应客户端的策略，PTCP 直连的两个方向均使用访问端策略。

## 运行 frp 兼容示例

先停止原生客户端和网关，释放 6000 端口。保留或重新启动 8080 端口的 HTTP 服务。回到仓库根目录，另建私有工作目录并生成 [frp 本机联调凭据](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/docs/frp_zh.md#在一台机器上试通)。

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

在两个终端中分别切换到新输出的目录。先运行 `./server`，再运行 `http_proxy= ./client`，本机联调时跳过环境中的出口代理。控制端口为 7000。访问同一地址的 6000 端口验证结果。先停止客户端，再停止网关。

两端都要求 TLS 及非空 Token 或 OIDC 认证。客户端需要指定可信 CA 或使用系统根证书验证网关。此例信任 `localhost` 对应的 `gateway.crt`。私钥 `gateway.key` 只保存在网关上。frp 模式中凭据的相对路径从进程工作目录解析。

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

### 嵌入网关

将以下代码放入宿主项目的 `src/main.rs`，并把 `frps.toml` 放到工作目录，或通过第一个参数指定配置文件路径。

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

- `Gateway::load_frp` 校验配置。先取得 `Observer`，再运行 `serve_network()` 接收网络客户端。丢弃服务 Future 会停止网关。
- `serve(listener, false)` 接受一个进程内身份。多个身份共用网关时，先运行 `serve_pool`，再等待 `VirtualPool::attach`。保留每个 `VirtualLease` 至退出，释放租约后对应连接器失效。
- 仅使用虚拟连接时，网关不监听网络控制端口，需关闭 KCP 和 QUIC 控制端口。业务映射仍可监听真实端口。
- 保持 frp SSH 网关、HTTP 管理、指标监听和 Prometheus 关闭。映射被拒绝时检查 `allowPorts` 和端口占用。

## 许可证

MIT，详见包内 LICENSE 文件。

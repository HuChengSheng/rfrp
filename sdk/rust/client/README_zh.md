# rfrp-client

[English](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/README.md) · [已发布 API](https://docs.rs/rfrp-client/0.3.0/rfrp_client/) · [示例](https://github.com/HuChengSheng/rfrp/tree/v0.3.0/sdk/rust/client/examples) · [项目主页](https://github.com/HuChengSheng/rfrp)

在 Tokio 应用中将本地服务映射到网关。客户端应用只需依赖客户端 SDK。宿主提供 Tokio 运行时并管理退出。两种模式都读取已有的可信配置文件，嵌入式宿主不能通过 SDK 执行外部凭据命令。

| 模式 | 入口 | 对端 |
|---|---|---|
| 原生 | `NativeClient::start` | 已发布的 0.3.0 包与 v0.3.0 端点配对。本地源码构建请使用同一修订的对端。 |
| frp | `Client::start_frp` | 官方 frp v0.72.0 或运行兼容模式的 rfrp。 |

## 添加依赖

示例使用 Rust 1.97.1、C/C++ 编译器、CMake 和 Perl。从 [crates.io](https://crates.io/crates/rfrp-client/0.3.0) 安装时，在宿主的 `Cargo.toml` 中添加以下依赖。请保留已发布包默认启用的 `client` 特性，以便编译客户端引擎。

```toml
[dependencies]
rfrp-client = "0.3.0"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

v0.3.0 SDK 可直接使用两种模式。v0.1.1 SDK 仅提供 frp 兼容接口。原生模式下，v0.3.0 与 v0.2.0、v0.1.1 的端点无法互通，请同时升级客户端和网关。

以下示例使用 [v0.3.0 源码](https://github.com/HuChengSheng/rfrp/tree/v0.3.0)。本地开发时，也可以将依赖改为 `rfrp-client = { path = "/path/to/rfrp/sdk/rust/client" }` 并替换为实际路径。

## 运行原生示例

[客户端示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.rs)和[网关示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/examples/native_server.rs)将 TCP 连接从 `127.0.0.1:6000` 转发到 `127.0.0.1:8080`。[网关配置](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/examples/native_server.toml)只允许映射 6000 端口。[客户端配置](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.toml)使用 `demo` 账户认证，`demo-laptop` 是实例标识。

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

示例默认使用 TLS 1.3 和自动证书。即使后端使用 HTTP，也无需修改隧道加密选项。更换协议时，在两端的 `transport.protocol` 中设置相同的值，可选 `tcp`、`websocket`、`wss` 或 `quic`。使用 QUIC 时请放通网关 UDP 端口。见[原生配置](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration_zh.md)。

## 原生客户端生命周期

调用 [`NativeClient::start(path).await?`](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/examples/native_client.rs) 前请准备配置文件。保留返回的客户端句柄，用下表中的方法查询和管理客户端。宿主程序负责处理 Ctrl+C 和退出信号。

| 任务 | 宿主调用 |
|---|---|
| 检查注册 | `client.status()` 读取本地状态。确认 `phase == "online"` 且目标服务的 `status == "running"`。出现 `suspended` 时检查端口授权。 |
| 排查断开 | 用 `client.status()` 查看 `services[].work`。`failed` 表示转发失败，`policy_closed` 表示策略变更导致关闭。v0.3.0 另有 `reset` 表示访问端或后端重置连接。旧版 SDK 可能省略此字段。 |
| 查看路由 | `client.health().await` 另向网关查询路由决策，读取 `services[i].route_health.state` 和可选的 `routes_revision`。查询不可用时不能据此判定后端故障。 |
| 重载配置 | 启动前设置 `local_reload = true`。编辑原文件，核对 `client.reload(true, None).await?` 的结果，将其中的 `preview_id` 字符串传给 `client.reload(false, Some(id)).await?`。切换账户或启动凭据时重新创建客户端。 |
| 持久化映射 | 启用 `local_reload`、`dynamic_services`，将 `store_file = "routes.store"` 放在可写目录下。用 `client.store()?` 获取 `revision`，调用 `client.edit_store(change, Some(revision), true).await?` 预览。再次提交相同变更时将最后一个参数改为 `false` 以应用。 |
| 关闭 | `client.close().await?` 停止重连并等待后台任务退出。直接释放句柄只发起取消。 |

`StoreEdit::Add` 和 `StoreEdit::Set` 接受 `StoreEntry::Service` 或 `StoreEntry::Access`，`StoreEdit::Remove` 按名称删除。PTCP 和 PUDP 访问入口的动态变更显示在 `access_changes` 中。删除或替换入口会关闭其已有连接。

省略 `transport.compression` 时默认为 `auto`。服务的 `compression: None` 继承客户端默认值，`Some(Compression::Auto)` 在默认值改变后仍保留自动压缩。混合密钥和外部输入的服务建议使用 `Some(Compression::Off)`。详见[压缩](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration_zh.md#压缩)与[重载设置](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/configuration_zh.md#重载)。

## 运行 frp 兼容示例

先停止原生客户端和网关，释放 6000 端口。保留或重新启动 8080 端口的 HTTP 服务。回到仓库根目录，另建私有工作目录并生成 [frp 本机联调凭据](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/docs/frp_zh.md#在一台机器上试通)。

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

### 嵌入客户端

将以下代码放入宿主项目的 `src/main.rs`，并把 `frpc.toml` 放到工作目录，或通过第一个参数指定配置文件路径。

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

- `wait_applied(1)` 确认初始路由已在本地应用。网关注册异步完成，`status()` 可查看注册拒绝，`control_session()` 可查看登录和重连错误。
- `update(path)` 允许修改 `proxies`、`visitors`、`includes` 和 `start`。`replace_routes(proxies, visitors)` 在内存中替换全部路由。将返回的修订号传给 `wait_applied`。
- `drain(grace)` 撤销路由并等待已分配的流结束，返回 `Drained`、`TimedOut` 或 `Disconnected`。需要立即取消并等待任务退出时调用 `close()`。
- 使用 `start_virtual` 时，用户名和客户端 ID 要与连接器一致。选择 TCP，保留 TLS 验证，省略代理和源 IP。嵌入式 frp 客户端请关闭 `rfrpLocalStatus`、`webServer`、`metricsServer`、Store 和 VirtualNet。

## 许可证

MIT，详见包内 LICENSE 文件。

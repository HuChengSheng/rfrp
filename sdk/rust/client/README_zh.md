# rfrp-client

[English](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README.md) · [API 文档](https://docs.rs/rfrp-client/0.3.1/rfrp_client/) · [示例代码](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/client/examples) · [项目主页](https://github.com/HuChengSheng/rfrp)

在你的 Tokio 应用中直接嵌入 `rfrp` 客户端，无需额外部署独立进程（支持原生模式与官方 frp v0.72.0 兼容模式；出于安全默认禁用外部凭据命令 `TokenSourceExec`）。

| 模式 | 启动入口 | 适用对端 |
|---|---|---|
| 原生模式 | `NativeClient::start` | 同版本（v0.3.1）的 `rfrps` 或 `rfrp-server` |
| frp 兼容模式 | `Client::start_frp` | 官方 `frps` v0.72.0 或 `rfrps --mode frp` |

## 1. 添加依赖

从 [crates.io](https://crates.io/crates/rfrp-client/0.3.1) 安装（编译环境需 Rust 1.97.1+、C/C++ 编译器、CMake 与 Perl）：

```toml
[dependencies]
rfrp-client = "0.3.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## 2. 原生模式最小用法

准备好配置文件（参考[原生配置说明](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md)与 [`native_client.toml`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/examples/native_client.toml)），以下示例演示启动与停止（完整示例见 [`native_client.rs`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/examples/native_client.rs)）：

```rust
use rfrp_client::NativeClient;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let client = NativeClient::start("native_client.toml").await?;
    println!("Client status: {}", client.status());
    tokio::signal::ctrl_c().await?;
    client.close().await
}
```

`NativeClient::start` 返回后仍会在后台注册。第一次调用 `status()` 时可能还在连接。发送业务请求前，确认 `phase = "online"` 且目标服务的 `status = "running"`。`close()` 取消后台任务并等待资源回收。需要让在途请求完成时，先在宿主应用中排空请求。

**常用管理方法：**

| 操作 | 调用方式 |
|---|---|
| 查看连接与映射状态 | `client.status()`（检查 `phase == "online"`、`services[].status == "running"` 及 `services[].work` 统计） |
| 查询网关路由健康度 | `client.health().await`（返回各服务在网关上的 `route_health.state`） |
| 热重载配置文件 | 配置开启 `local_reload = true` 后，先 `client.reload(true, None).await?` 预览，再传 `preview_id` 给 `client.reload(false, Some(id)).await?` |
| 在线持久化映射 | 在启动前启用 `local_reload`、`dynamic_services` 和 `store_file`，确保存储目录可写且端口已获授权。从 `client.store()?` 读取 `revision`，再调用 `client.edit_store(change, Some(rev), dry_run).await?`。 |
| 停止 | `client.close().await?` 取消重连，等待后台任务退出。 |

原生示例只授权 `6000`。要追加 `6001`，先在 `native_server.toml` 将 `[auth]` 下的端口范围改为 `allow_ports = ["6000-6001"]`，再在 `native_client.toml` 首个表头前添加 `local_reload = true`、`dynamic_services = true` 和 `store_file = "routes.store"`。

在[源码仓库](https://github.com/HuChengSheng/rfrp/tree/v0.3.1)根目录试跑原生客户端与服务端示例：

```sh
cargo build --locked -p rfrp-client -p rfrp-server --examples
```

将 `sdk/rust/server/examples/native_server.toml` 与 `sdk/rust/client/examples/native_client.toml` 复制到同一私有目录，执行 `(umask 077 && openssl rand -hex 32 > native.key)`。在该目录用两个终端依次运行 `target/debug/examples/` 中的 `native_server` 和 `native_client`（使用可执行文件的绝对路径）。确认内网服务正在 `127.0.0.1:8080` 运行，再访问 `127.0.0.1:6000`。

## 运行 frp 兼容示例

使用 `Client::start_frp` 读取官方 frp 格式配置（嵌入模式要求启用 TLS、验证网关证书并配置非空 Token 或 OIDC；不启动 Web 面板、监控、Store 与 VirtualNet）。

可参考 [frp 本机测试步骤](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md#在一台机器上试通)生成 `frp.token` 与测试证书 `gateway.crt` / `gateway.key`，配合下方的 `frpc.toml` 与 Rust 代码运行：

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

### 嵌入客户端代码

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

- `update(path)` 或 `replace_routes(proxies, visitors)` 可在线热更新路由，并将返回的版本号传给 `wait_applied` 等待应用。
- `drain(grace)` 先撤销映射再等待存量连接结束；需要立即终止可调用 `close()`。

## 许可证

MIT，详见包内 LICENSE 文件。

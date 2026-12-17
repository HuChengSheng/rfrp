# rfrp-client

[English](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client/README.md) · [API 文档](https://docs.rs/rfrp-client) · [示例](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client/examples) · [项目主页](https://github.com/HuChengSheng/rfrp)

在 Rust 应用内连接网关，将本地服务映射到网关端口。宿主应用管理 Tokio 运行时和退出信号，客户端在后台处理重连。连接网络网关时只需要客户端 SDK。

## 添加依赖

使用 Rust 1.97.1 或兼容工具链，并准备 C/C++ 编译器、CMake 和 Perl。本地开发可以使用 `rfrp-client = { path = "/path/to/rfrp/sdk/rust/client" }`。从 [crates.io](https://crates.io/crates/rfrp-client) 安装时，在宿主项目的 Cargo.toml 中添加以下依赖。使用 `Client` 时请保留默认的 `client` 特性。

```toml
[dependencies]
rfrp-client = "0.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## 在本机运行

SDK 使用 frp 格式的配置，要求 TLS 和非空 Token 或 OIDC。原生快捷启动配置使用另一套协议。本例将网关的 6000 端口映射到客户端本机的 8080 端口。

1. 参考[本机联调指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md)，在私有工作目录中生成 `frp.token`、`gateway.crt` 和 `gateway.key`。私钥只交给网关。在本机 8080 端口启动测试服务。
2. 本机联调时，将测试凭据放在工作目录中，在仓库根目录用两个终端先运行[网关](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server)，再运行[客户端](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client)。以下命令启动客户端示例。

```sh
cargo run -p rfrp-client --example client -- sdk/rust/client/examples/frpc.toml
```

3. 如果后端提供 HTTP 服务，访问 `http://127.0.0.1:6000/` 验证映射。按 Ctrl+C 先停止客户端，再停止网关。

## frpc.toml 配置

[示例配置](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client/examples/frpc.toml)使用相对路径。从凭据所在目录启动程序，或在配置中填写绝对路径。跨主机部署时，请调整网关地址、证书名称和访问控制。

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

## 嵌入客户端

将以下代码放入宿主项目的 `src/main.rs`，把 `frpc.toml` 放到工作目录，或通过第一个命令行参数指定配置文件路径。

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

## 生命周期与故障排查

- 保留 `Client` 句柄。释放句柄会取消会话，`close().await` 会等待后台任务退出。`drain(grace).await` 先撤销映射，再等待已分配的流结束，返回 `Drained`、`TimedOut` 或 `Disconnected`。
- `wait_applied(1)` 确认首份配置已在本地应用。网关异步注册映射。用 `status()` 查看注册失败原因，用 `control_session()` 查看认证和重连状态。端口已监听但访问失败时，检查本地 8080 服务。
- `update(path)` 重新加载路由，`replace_routes(proxies, visitors)` 在内存中替换整组路由。使用返回的修订号等待应用完成。更改认证或传输参数后需要重建客户端。
- 进程内连接使用 `start_virtual`，身份必须与连接器匹配。证书校验失败时，检查 CA、主机名和证书有效期。保持管理端口、指标端口、Store 和 VirtualNet 关闭。

## 许可证

MIT，详见包内 LICENSE 文件。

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

## 原生客户端

当前源码新增 `NativeClient`，需通过上面的本地路径依赖使用。读取已有的 `rfrpc.toml`。宿主拥有 Tokio 运行时，不启动 CLI 和管理监听。`status()` 查看当前状态，开启 `local_reload` 后支持 `reload(true, None)` 预览和 `reload(false, Some(id))` 应用。

`service.health().await` 额外向当前网关查询已注册服务的路由健康状态。结果中读取 `services[i].route_health.state`。网关返回共享路由数据时，`routes_revision` 表示网关路由版本。查询失败时显示 `unavailable`，不会主动探测应用。普通 `status()` 保持本地读取。

当前源码可通过 `auth.name` 选择具名隧道账户，在 `[auth]` 下填写相应凭据。省略名称时请求全局授权。`client_id` 标识运行实例。切换账户或凭据后请重新创建客户端。SDK 禁止执行外部凭据命令。

如需在线增删或更换 PTCP、PUDP 本地入口，在启动前同时设置 `local_reload = true` 和 `dynamic_services = true`。预览中的 `access_changes` 列出受影响的入口。应用时网关会核对访问权限，移除或替换的入口会关闭已有连接。

在客户端顶层启用 `local_reload = true`、`dynamic_services = true` 和 `store_file = "routes.store"`。调用 `service.store()?` 读取持久版本和条目。使用 `StoreEdit::Add`、`StoreEdit::Set` 或 `StoreEdit::Remove` 构造修改，`service.edit_store(change, Some(revision), true).await?` 预览，最后一个参数传 `false` 时应用。按需使用 `StoreEntry::Service` 或 `StoreEntry::Access`。宿主负责提供可写目录。

在原生模式中省略 `transport.compression` 等同于 `auto`。构造 `StoreEntry::Service` 时，传入 `compression: None` 继承客户端默认值。使用 `compression: Some(Compression::Auto)` 可让服务保持自动压缩，即使客户端默认值后来改为 `off`。混有密钥和外部输入的敏感业务建议使用 `Some(Compression::Off)`。直连由访问端的传输配置决定压缩方式。详见[压缩策略与重载](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#压缩)。

控制连接和工作连接默认使用 TLS 1.3，转发 HTTP 也不改变此设置。仅在另有保护的网络中，才考虑在两端显式配置 `transport.encryption = "off"` 并使用独立的 SCRAM 凭据启用明文传输。

使用当前源码时，可在两端的 `[transport]` 表中设置 `protocol = "quic"`，并放通网关 UDP 端口，默认 7443。QUIC 始终使用 TLS 1.3 和独立双向流，明文 SCRAM 仅适用于 TCP。

```rust
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
let service = rfrp_client::NativeClient::start("rfrpc.toml").await?;
tokio::signal::ctrl_c().await?;
service.close().await?;
Ok(())
}
```

## 在本机运行兼容模式

下面的示例使用 frp 格式的配置，要求 TLS 和非空 Token 或 OIDC。原生快捷启动配置使用另一套协议。本例将网关的 6000 端口映射到客户端本机的 8080 端口。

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

# rfrp-server

[English](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server/README.md) · [API 文档](https://docs.rs/rfrp-server) · [示例](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server/examples) · [项目主页](https://github.com/HuChengSheng/rfrp)

在 Rust 应用内接收隧道客户端连接。宿主应用管理 Tokio 运行时、服务任务和退出信号。只运行网关时，直接依赖 `rfrp-server` 即可。为共享进程内通道类型，Cargo 会引入已关闭默认特性的 `rfrp-client`。只有启用客户端特性才会编译客户端引擎。

## 添加依赖

使用 Rust 1.97.1 或兼容工具链，并准备 C/C++ 编译器、CMake 和 Perl。本地开发可以使用 `rfrp-server = { path = "/path/to/rfrp/sdk/rust/server" }`。从 [crates.io](https://crates.io/crates/rfrp-server) 安装时，在宿主项目的 Cargo.toml 中添加以下依赖。

```toml
[dependencies]
rfrp-server = "0.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## 原生网关

当前源码支持 [SSH 反向转发](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#ssh-反向转发)。显式配置 `[ssh]` 时，`serve_network()` 会同时启动只接受公钥认证的独立监听。省略该表即可关闭 SSH。丢弃服务 future 会停止两处监听。

当前源码新增 `NativeGateway`，需通过上面的本地路径依赖使用。传入已有的 `rfrps.toml`，关闭 `web.enabled` 或省略 `[web]`。宿主控制网络任务的生命周期，丢弃服务 future 即停止监听，可用 `observer()` 查看本进程中的运行数据。

调用 `serve_network()` 前先取得 `let policy = gateway.private_policy();`。修改原文件的 `[[private_services]]` 后调用 `policy.preview().await?`，核对变更，再将返回结果的 `previewId` 字符串传给 `policy.apply(id).await?`。`policy.summary()` 返回规则版本和规则数。只读 `observer()` 不具备重载权限。

原生账户网关在调用 `serve_network()` 前通过 `gateway.users()` 取得 `Some(Users)`。独立设备授权模式没有该句柄。用 `users.list()` 查看账户名、认证方式和有效端口，`users.summary()` 返回版本、启用数量和禁用数量。撤销 office 时在原文件中将 `[auth.users.office]` 表的内容替换为 `enabled = false`。先核对 `users.preview().await?` 的结果，再将其中的 `previewId` 传给 `users.apply(id).await?`。撤销会断开该账户的所有会话。嵌入式网关禁止执行外部凭据命令。

在 `serve_network()` 前调用 `gateway.shared_routes()` 获取 `SharedRoutes`。改动已有监听端口的 `[[routes]]` 后，使用 `routes.preview().await?` 查看变更，核对后调用 `routes.apply(id).await?`。编号取自预览结果的 `previewId`。`routes.summary()` 返回生效版本及规则数。现有 HTTP 连接的下一次请求也会使用新规则。

调用 `serve_network()` 前使用 `gateway.site_certificates()` 获取站点证书句柄。网关没有解密 HTTPS 或 TCPMUX 时返回 `None`。部署新证书后，调用 `sites.preview().await?`，核对 `changes`，再用返回的 `previewId` 调用 `sites.apply(id).await?`。`sites.snapshot()` 返回当前生效的版本和证书摘要。

原生网关按每个客户端的[压缩策略](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#压缩)执行，`rfrps.toml` 不接受 `transport.compression`。私有中转的两段链路分别由各自的客户端决定。直连时双向使用访问端策略。

控制连接和工作连接默认使用 TLS 1.3，转发 HTTP 也不改变此设置。仅在另有保护的网络中，才考虑在两端显式配置 `transport.encryption = "off"` 并使用独立的 SCRAM 凭据启用明文传输。

使用当前源码时，可在两端的 `[transport]` 表中设置 `protocol = "quic"`，并放通网关 UDP 端口，默认 7443。QUIC 始终使用 TLS 1.3 和独立双向流，明文 SCRAM 仅适用于 TCP。

```rust
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
let gateway = rfrp_server::NativeGateway::load("rfrps.toml").await?;
let observer = gateway.observer();
tokio::select! {
    result = gateway.serve_network() => result?,
    stop = tokio::signal::ctrl_c() => stop?,
}
Ok(())
}
```

## 在本机运行兼容模式

下面的示例使用 frp 格式的配置，要求 TLS 和非空 Token 或 OIDC。原生快捷启动配置使用另一套协议。本例将网关的 6000 端口映射到客户端本机的 8080 端口。

1. 参考[本机联调指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md)，在私有工作目录中生成 `frp.token`、`gateway.crt` 和 `gateway.key`。私钥只交给网关。在本机 8080 端口启动测试服务。
2. 本机联调时，将测试凭据放在工作目录中，在仓库根目录用两个终端先运行[网关](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server)，再运行[客户端](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/client)。以下命令启动网关示例。

```sh
cargo run -p rfrp-server --example server -- sdk/rust/server/examples/frps.toml
```

3. 如果后端提供 HTTP 服务，访问 `http://127.0.0.1:6000/` 验证映射。按 Ctrl+C 先停止客户端，再停止网关。

## frps.toml 配置

[示例配置](https://github.com/HuChengSheng/rfrp/tree/main/sdk/rust/server/examples/frps.toml)使用相对路径。从凭据所在目录启动程序，或在配置中填写绝对路径。跨主机部署时，请调整网关地址、证书名称和访问控制。

```toml
bindAddr = "127.0.0.1"
bindPort = 7000
proxyBindAddr = "127.0.0.1"
allowPorts = [{ single = 6000 }]
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
transport.tls.force = true
transport.tls.certFile = "gateway.crt"
transport.tls.keyFile = "gateway.key"
```

## 嵌入网关

将以下代码放入宿主项目的 `src/main.rs`，把 `frps.toml` 放到工作目录，或通过第一个命令行参数指定配置文件路径。

```rust
use rfrp_server::Gateway;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os().nth(1).unwrap_or_else(|| "frps.toml".into());
    let gateway = Gateway::load_frp(path).await?;
    let observer = gateway.observer();
    tokio::select! {
        result = gateway.serve_network() => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            println!("Gateway status: {}", observer.query("status", 0)?);
            Ok(())
        }
    }
}
```

## 生命周期与故障排查

- `Gateway::load_frp` 加载配置，运行 `serve_network()` 后开始监听。如果绑定失败，检查端口是否被占用。丢弃服务 Future 即可停止网关。
- 启动服务前获取 `Observer`。用 `query("status", 0)` 查询快照，用 `live("clients", None)` 开始分页，随后传入返回的游标。列表变化时从第一页重新查询。
- `serve(listener, false)` 接受一个进程内身份。多个身份共用网关时，先运行 `serve_pool`，再等待 `VirtualPool::attach`。保留租约，释放租约后对应的连接器失效。
- 保持 SSH 网关、HTTP 管理、指标监听和 Prometheus 关闭。登录失败时核对令牌、TLS 信任和服务端名称。注册失败时检查 `allowPorts` 和已有监听端口。

## 许可证

MIT，详见包内 LICENSE 文件。

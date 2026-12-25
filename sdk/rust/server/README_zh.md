# rfrp-server

[English](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README.md) · [API 文档](https://docs.rs/rfrp-server/0.3.1/rfrp_server/) · [示例代码](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/server/examples) · [项目主页](https://github.com/HuChengSheng/rfrp)

在你的 Tokio 应用中嵌入 `rfrp` 服务端网关，接收隧道客户端并对外监听映射端口（支持原生模式与官方 frp v0.72.0 兼容模式；不启动内置 Web 面板、Prometheus 监听与外部凭据命令）。

| 模式 | 启动入口 | 适用对端 |
|---|---|---|
| 原生模式 | `NativeGateway::load` | 同版本（v0.3.1）的 `rfrpc`、`rfrp-client` 或 OpenSSH 客户端 |
| frp 兼容模式 | `Gateway::load_frp` | 官方 `frpc` v0.72.0 或 `rfrpc --mode frp` |

## 1. 添加依赖

从 [crates.io](https://crates.io/crates/rfrp-server/0.3.1) 安装（编译环境需 Rust 1.97.1+、C/C++ 编译器、CMake 与 Perl）：

```toml
[dependencies]
rfrp-server = "0.3.1"
anyhow = "1"
tokio = { version = "1", features = ["macros", "rt", "signal", "time", "net"] }
```

## 2. 原生模式最小用法

加载网关配置（参考[原生配置说明](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md)与 [`native_server.toml`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/examples/native_server.toml)，省略 `[web]` 与 `[metrics]`），在调用 `serve_network()` 前保存所需的观测或热重载句柄，丢弃服务 Future 即可停止网关（完整示例见 [`native_server.rs`](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/examples/native_server.rs)）：

```rust
use rfrp_server::NativeGateway;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let gateway = NativeGateway::load("native_server.toml").await?;
    let observer = gateway.observer();
    tokio::select! {
        res = gateway.serve_network() => res,
        _ = tokio::signal::ctrl_c() => {
            println!("Status on exit: {}", observer.query("status", 0)?);
            Ok(())
        }
    }
}
```

原生模式下客户端可操作 Store，网关可选配 SSH 监听。嵌入式 frp 模式不提供 Store 和 frp SSH 网关。两种模式均不启动内置 Web 控制台、Prometheus 监听或外部凭据命令。

在 `serve_network()` 前取得以下句柄。重载时先调用 `preview().await?`，确认预览后再调用 `apply(preview_id).await?`。

| 句柄 | 用途 |
|---|---|
| `gateway.observer()` | `query("status", 0)` 查询在线数与累计流量；`live("clients", cursor)` 分页查询实时会话 |
| `gateway.users()` | 查看或热重载 `[auth]` / `[auth.users.*]` 账户与端口权限 |
| `gateway.shared_routes()` | 热重载已有监听端口上的 `[[routes]]` 共享 HTTP/HTTPS/TCP 路由 |
| `gateway.private_policy()` | 热重载 `[[private_services]]` 私有服务访问白名单 |
| `gateway.site_certificates()` | 在线轮换网关解密 HTTPS / 安全 TCPMUX 的站点证书 |

在[源码仓库](https://github.com/HuChengSheng/rfrp/tree/v0.3.1)根目录可编译全套示例：`cargo build --locked -p rfrp-client -p rfrp-server --examples`。

## 运行 frp 兼容示例

使用 `Gateway::load_frp` 读取官方 `frps.toml`（嵌入模式要求开启 `transport.tls.force = true` 与非空 Token 或 OIDC 认证；保持 Web 管理面板、Prometheus 与 frp SSH 网关关闭）。

按 [frp 本机测试步骤](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md#在一台机器上试通)生成 `frp.token` 与测试证书 `gateway.crt` / `gateway.key`，配合下方 `frps.toml` 与 Rust 代码运行：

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

### 嵌入网关代码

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

- 除监听真实网络外，也可通过 `serve(listener, false)` 或 `serve_pool` + `VirtualPool::attach` 承载同进程内存虚拟通道。

## 许可证

MIT，详见包内 LICENSE 文件。

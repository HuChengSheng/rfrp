# frp 兼容模式

[中文首页](../README_zh.md) · [English](frp.md) · [原生配置参考](configuration_zh.md) · [frp v0.72.0 使用说明（英文）](upstream/frp-v0.72.0.md)

有一端仍使用官方程序时，只给 Rust 程序加 `--mode frp`。使用原来的 frp 配置，保持两端的认证、传输和端口设置一致。原生模式的 Connection Key、自动证书及 `[[services]]` 采用另一套协议。原生模式的 7443 和兼容示例中的 7000 都可修改。

| 计划 | 网关命令 | 客户端命令 |
|---|---|---|
| 只换客户端 | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| 只换网关 | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| 两端都换，沿用 frp 配置 | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

## 在一台机器上试通

准备安装了 OpenSSL 的私有工作目录，在回环地址的 8080 端口启动一个测试 Web 服务。示例将控制端口与映射端口都绑定到回环地址，适合在同一机器上分终端运行。切换到真实网络时，分别设置网关的监听网卡和客户端的网关地址，替换为与网关名称匹配的证书，并限制可访问的来源。

先在类 Unix 终端生成测试密钥和短期证书。已有部署沿用原有凭据，请勿覆盖。

```sh
umask 077
openssl rand -hex 32 > frp.token
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 7 \
  -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost" \
  -addext "basicConstraints=CA:FALSE" -keyout gateway.key -out gateway.crt
```

### 网关文件 frps.toml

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

### 客户端文件 frpc.toml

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

本地测试让两端从同一目录启动。分机部署时客户端只需要受信任的 CA 或证书、Token 文件以及自身配置。网关私钥只保留在网关。上例选择 v2，接入只支持 v1 的端点时把 `transport.wireProtocol` 改为 `"v1"`。

先校验 Rust 端要加载的配置，再从上表选择一行，先运行网关再运行客户端。

```sh
rfrps --mode frp verify -c frps.toml
rfrpc --mode frp verify -c frpc.toml
```

浏览器或 curl 应该看到 8080 上应用返回的内容。

```sh
curl http://127.0.0.1:6000/
```

## 继续沿用现有配置

- 原始 frp 配置支持 TOML、YAML、JSON 及旧 INI。可先通过 `rfrpc help migrate` 或 `rfrps help migrate` 查看 INI 转换选项。迁移前在单独目录保留原配置。
- 需要通过 `rfrpc -c launch.toml` 固定兼容版本时，使用下面的包装文件。网关对应将 `config_file` 改成 `frps.toml` 并用 `rfrps -c launch.toml` 启动。文件内引用的相对路径要按实际运行目录核对。
- 沿用 frp 模式的 Token 或 OIDC。连接密钥与 Web 密码分开。服务端的 `transport.tls.force` 只规定必须使用 TLS，客户端仍需明确信任根和名称。
- 验收时先测试一条真实业务请求，再检查 `rfrps proxies`、`rfrps conn` 或原有 frp 管理接口。回退时停止替换的进程，确认端口释放，再恢复相应官方程序与原配置。

```toml
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### 兼容模式的动态映射

在 `frpc.toml` 顶层配置 `store.path = "frpc.store"`，由兼容模式保留 frp 的 Store 文件格式和管理 API。相对路径基于 `frpc.toml`。使用 `rfrpc --mode frp` 启动时会检查保存位置，写入受限会给出警告，已有的可读取映射仍会加载。请使用[读写目录挂载](docker_zh.md#启动时检查写权限)。原生模式的 `store_file` 使用独立格式，请为两种模式指定不同的文件。

## 按功能查阅

| 需求 | 对应的 frp 说明 |
|---|---|
| UDP、HTTP、自定义域名、HTTPS | [UDP 示例](upstream/frp-v0.72.0.md#forward-dns-query-requests) · [HTTP 示例](upstream/frp-v0.72.0.md#accessing-internal-web-services-with-custom-domains-in-lan) · [HTTPS](upstream/frp-v0.72.0.md#enable-https-for-a-local-https-service) |
| 私有服务、访问端和直连 | [STCP](upstream/frp-v0.72.0.md#expose-your-service-privately) · [XTCP](upstream/frp-v0.72.0.md#p2p-mode) |
| 认证与传输 | [Token 与 OIDC](upstream/frp-v0.72.0.md#authenticating-the-client) · [TLS](upstream/frp-v0.72.0.md#tls) · [QUIC](upstream/frp-v0.72.0.md#support-quic-protocol) |
| 路由和后端 | [负载均衡](upstream/frp-v0.72.0.md#load-balancing) · [健康检查](upstream/frp-v0.72.0.md#service-health-check) · [客户端插件](upstream/frp-v0.72.0.md#client-plugins) |

随附的上游说明介绍 frp 自身的功能。rfrp 使用自己的控制台和诊断接口，不模拟 Go 运行时。对于实际部署，请核对目标版本、所需插件和平台。

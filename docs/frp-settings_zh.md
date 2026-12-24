# frp 兼容模式配置与运维

[English](frp-settings.md) · [frp 兼容总览](frp_zh.md) · [映射示例](frp-examples_zh.md) · [58 项功能对照表](frp_zh.md#frp-功能兼容对照表)

本页汇总 `--mode frp` 下的常用配置选项与运维命令（字段名遵循官方 **frp v0.72.0** 规范，TOML 顶层字段请写在所有 `[[proxies]]` / `[[visitors]]` 表头之前）。

| 主题 | 章节 |
|---|---|
| 配置文件与模板 | [格式与 INI 转换](#配置文件) · [环境变量与 `includes`](#环境变量与拆分文件) · [命名与元数据](#命名与元数据) · [连续端口模板](#端口范围) |
| 管理、重载与监控 | [网关仪表盘](#网关仪表盘) · [客户端 Web API](#客户端-web-界面) · [Store](#store) · [CLI 状态查询](#状态查询) · [热重载](#重载) · [Prometheus](#监控) |
| 认证与安全 | [Token](#token) · [OIDC](#oidc) · [TLS 与双向 TLS](#tls) · [按代理加密与压缩](#加密与压缩) |
| 传输与流量治理 | [端口与复用](#端口) · [TCP / KCP / QUIC / WS](#传输) · [出站代理](#出站代理) · [连接池](#连接池) · [带宽限制](#带宽) · [负载均衡与健康检查](#负载均衡) |

## 配置文件

支持 TOML（推荐）、YAML、JSON 与旧版 INI（可用 `rfrpc help migrate` 查看 INI 转 TOML 命令）。`rfrp` 默认拒绝未知字段，切回官方程序前可用 `verify --upstream` 检查是否包含扩展字段（见[回退检查](frp_zh.md#切回官方程序前的检查)）。

### 环境变量与拆分文件

在 `frpc.toml` 顶层使用 `includes = ["routes/*.toml"]` 加载代理分片。模板通过 `{{ .Envs.VAR_NAME }}` 引用环境变量。数字端口不加引号。运行示例前在启动进程的环境中设置变量。

```sh
export GUIDE_PORT=6000
```

仅设置所需的变量。本机试用时，在运行示例的同一终端为不同管理接口分别生成临时密码。

```sh
GUIDE_WEB_PASS=$(openssl rand -hex 32) || exit 1
GUIDE_CLIENT_PASS=$(openssl rand -hex 32) || exit 1
GUIDE_METRICS_PASS=$(openssl rand -hex 32) || exit 1
GUIDE_GROUP=$(openssl rand -hex 32) || exit 1
export GUIDE_WEB_PASS GUIDE_CLIENT_PASS GUIDE_METRICS_PASS GUIDE_GROUP
```

部署时通过服务管理器注入固定值。同一组的成员使用同一个 `GUIDE_GROUP`。`GUIDE_OIDC_SECRET` 从身份服务获取。启动和校验配置前执行各节的非空检查，`verify` 无法检查所有空值。

```toml
[[proxies]]
name = "guide"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = {{ .Envs.GUIDE_PORT }}
```

用 `rfrpc --mode frp --config-dir ./clients` 启动目录中的多个客户端实例。

### 命名与元数据

顶层设置 `user = "lab"` 后，代理 `web` 在网关注册为 `lab.web`（跨用户 STCP/XTCP 访问端需填 `serverUser = "lab"`）。可用 `metadatas.site = "east"` 或代理级 `annotations.owner = "ops"` 添加非敏感标签。

### 端口范围

使用 Go 模板批量展开连续端口（网关 `allowPorts` 需放通 `[{ start = 6000, end = 6002 }]`）：

```gotemplate
{{ range $_, $pair := parseNumberRangePair "8080-8082" "6000-6002" }}
[[proxies]]
name = "app-{{ $pair.Second }}"
type = "tcp"
localIP = "127.0.0.1"
localPort = {{ $pair.First }}
remotePort = {{ $pair.Second }}
{{ end }}
```

## 管理入口

### 网关仪表盘

在 `frps.toml` 中启用仪表盘。非回环地址还需配置 `webServer.tls.certFile`、`webServer.tls.keyFile` 及登录凭据。

```sh
: "${GUIDE_WEB_PASS:?Set GUIDE_WEB_PASS before starting the process}"
```

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7500
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_WEB_PASS }}"
```

### 客户端 Web 界面

需要通过 HTTP API 热重载或读写 Store 时，在 `frpc.toml` 顶层开启。

```sh
: "${GUIDE_CLIENT_PASS:?Set GUIDE_CLIENT_PASS before starting the process}"
```

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7400
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_CLIENT_PASS }}"
```

### Store

在 `frpc.toml` 顶部设置 `store.path = "frpc.store"`，确保目录可写。要通过 HTTP 管理，请同时开启上面的 `webServer` 并使用 HTTP Basic 认证。

| 操作 | 代理 | 访问端 |
|---|---|---|
| GET / POST | `/api/store/proxies` | `/api/store/visitors` |
| GET / PUT / DELETE | `/api/store/proxies/{name}` | `/api/store/visitors/{name}` |

用 `curl -fsS -u ops http://127.0.0.1:7400/api/store/proxies` 查看 Store 中的代理。仅写在 `frpc.toml` 的代理不会出现在这里。对已有条目，按名称查询，例如 `/api/store/proxies/web`。

`POST` 和 `PUT` 需发送 JSON，包含 `name`、`type` 和对应的类型配置对象。`PUT` 的名称须与路径一致。遇到 `400` 先检查正文。遇到 `405` 检查是否把 `PUT` 或 `DELETE` 发到了缺少名称的集合路径。

### 状态查询

与官方 `frpc status` 必须依赖 Web 端口不同，`rfrpc` 单文件启动时默认提供同用户本机 IPC 查询：

```sh
rfrpc st --mode frp -c frpc.toml
rfrps status
rfrps proxy 6000
```

### 重载

客户端开启 `webServer` 后，编辑 `frpc.toml`（修改代理、访问端或 STUN；更新 `dnsServer` 额外加 `--dns`）即可热重载：

```sh
rfrpc --mode frp verify -c frpc.toml
rfrpc reload --mode frp -c frpc.toml
```

（修改登录凭据、传输协议或 `webServer` 监听地址需重启进程。）

### 重连与日志

- **启动失败也持续重试**：在 `frpc.toml` 顶层设置 `loginFailExit = false`（已登录后的断线默认自动重连）。
- **日志配置**：`log.to = "console"`（或文件路径）、`log.level = "info"`、`log.maxDays = 7`。

## 监控

在 `frps.toml` 或 `frpc.toml` 中开启独立 Prometheus 监听。

```sh
: "${GUIDE_METRICS_PASS:?Set GUIDE_METRICS_PASS before starting the process}"
```

```toml
metricsServer.addr = "127.0.0.1"
metricsServer.port = 7501
metricsServer.user = "monitor"
metricsServer.password = "{{ .Envs.GUIDE_METRICS_PASS }}"
```

- `GET /healthz` 匿名返回 `200`；`GET /metrics` 需 Basic 认证（`rfrpc` 输出 Rust 进程指标而非 `go_*` 指标）。

## 认证

### Token

默认认证方式，支持内联 `auth.token`、文件 `file`（推荐）或外部命令 `exec`（需启动参数 `--allow-unsafe=TokenSourceExec`）：

```toml
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
auth.additionalScopes = ["HeartBeats", "NewWorkConns"]   # 可选，两端需一致
```

### OIDC

对接 HTTPS 身份服务（`rfrpc` 拒绝 `insecureSkipVerify = true`，私有 CA 请配 `auth.oidc.trustedCaFile`）。

```sh
: "${GUIDE_OIDC_SECRET:?Set GUIDE_OIDC_SECRET before starting the process}"
```

```toml
# frps.toml
auth.method = "oidc"
auth.oidc.issuer = "https://id.example.org"
auth.oidc.audience = "guide-tunnel"

# frpc.toml
auth.method = "oidc"
auth.oidc.clientID = "guide-agent"
auth.oidc.clientSecret = "{{ .Envs.GUIDE_OIDC_SECRET }}"
auth.oidc.audience = "guide-tunnel"
auth.oidc.tokenEndpointURL = "https://id.example.org/oauth2/token"
```

### TLS

- **单向验证网关（推荐）**：`frps.toml` 配 `transport.tls.force = true`、`certFile`、`keyFile`；`frpc.toml` 配 `transport.tls.enable = true`、`serverName` 及 `trustedCaFile`（或 `useSystemCa = true`）。
- **双向 TLS（mTLS）**：网关额外加 `transport.tls.trustedCaFile` 校验客户端证书，客户端额外加自己的 `certFile` 与 `keyFile`（仍保留 Token 或 OIDC 认证）。

### 加密与压缩

写在单条 `[[proxies]]` 内部（隧道已开启 TLS 时通常无需再开 `useEncryption`）：

```toml
transport.useEncryption = false
transport.useCompression = true     # Snappy 压缩
```

## 端口

- `bindAddr` / `bindPort` 控制隧道端口；`proxyBindAddr` 控制业务监听网卡。
- `allowPorts = [{ single = 6000 }, { start = 6100, end = 6199 }]` 限制允许注册的端口范围；客户端 `remotePort = 0` 可自动申请空闲端口，`maxPortsPerClient` 限制单客户端占用端口数。

## 传输

`transport.tcpMux` 默认 `true`（yamux 多路复用）；`transport.wireProtocol` 可选 `"v1"`（默认）或 `"v2"`。

| 传输协议 | 网关 `frps.toml` | 客户端 `frpc.toml` |
|---|---|---|
| TCP（默认） | `bindPort = 7000` | `serverPort = 7000`、`transport.protocol = "tcp"` |
| KCP（UDP） | `kcpBindPort = 7001` | `serverPort = 7001`、`transport.protocol = "kcp"` |
| QUIC（UDP） | `quicBindPort = 7002` | `serverPort = 7002`、`transport.protocol = "quic"` |
| WebSocket / WSS | 复用 TCP `bindPort` | `transport.protocol = "websocket"` 或 `"wss"` |

### 出站代理

客户端顶层配置 `transport.proxyURL = "http://127.0.0.1:3128"`（支持 `http`、`https`、`socks5`、`ntlm`；未配置时也会读取小写环境变量 `http_proxy`；不适用于 QUIC）。

### 连接池

网关顶层 `transport.maxPoolCount = 5` 限制每个客户端预留上限，客户端顶层 `transport.poolCount = 2` 请求预留空闲工作连接数。

## 带宽

在单条 `[[proxies]]` 内配置限速（单位 `KB` 或 `MB`）：

```toml
transport.bandwidthLimit = "2MB"
transport.bandwidthLimitMode = "client"   # "client"（默认）或 "server"
```

## 负载均衡

多台客户端使用相同的 `remotePort`、`loadBalancer.group` 与 `loadBalancer.groupKey` 即可自动分流（HTTP 组内各成员的域名、认证与头改写规则须保持一致）。

```sh
: "${GUIDE_GROUP:?Set GUIDE_GROUP before starting the process}"
```

```toml
[[proxies]]
name = "guide-a"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = 6000
loadBalancer.group = "docs"
loadBalancer.groupKey = "{{ .Envs.GUIDE_GROUP }}"
healthCheck.type = "tcp"
healthCheck.intervalSeconds = 5
healthCheck.timeoutSeconds = 2
healthCheck.maxFailed = 2
```

### 健康检查

除 `healthCheck.type = "tcp"` 外，Web 服务可设为 `"http"` 并加 `healthCheck.path = "/ready"`（返回 `2xx` 视为健康），客户端可用 `rfrpc st guide-a -H --mode frp -c frpc.toml` 查看探测状态。

### 来源地址

后端支持 PROXY Protocol 时，在 `[[proxies]]` 内设置 `transport.proxyProtocolVersion = "v2"`（或 `"v1"`）。

## 嵌入式 SDK

Rust 应用可通过 `rfrp-client` 的 `Client::start_frp` 与 `rfrp-server` 的 `Gateway::load_frp` 直接嵌入兼容模式（要求开启 TLS 与 Token/OIDC 认证，详见[客户端 SDK](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README_zh.md#运行-frp-兼容示例)与[服务端 SDK](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README_zh.md#运行-frp-兼容示例)）。

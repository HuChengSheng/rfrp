# frp 兼容模式

[中文首页](../README_zh.md) · [English](frp.md) · [映射示例](frp-examples_zh.md) · [配置与运维](frp-settings_zh.md) · [58 项功能兼容对照表](#frp-功能兼容对照表) · [原生配置参考](configuration_zh.md)

使用 `--mode frp`，**rfrp v0.3.1** 可以直接读取现有的 `frps.toml` / `frpc.toml`（还支持 YAML、JSON 与旧 INI），与**官方 frp v0.72.0** 单端或双端互通（默认控制端口为 `7000`，而 rfrp 原生模式默认为 `7443`）。

| 部署方案 | 服务端命令 | 客户端命令 |
|---|---|---|
| 只替换客户端 | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| 只替换服务端 | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| 两端都换，保留原有 frp 配置 | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

## 在一台机器上试通

新建一个私有测试目录（模板也位于 [`docs/examples/frp/`](examples/frp/)），生成测试 Token 与自签 TLS 证书：

```sh
umask 077
mkdir -m 700 frp-test && cd frp-test || exit 1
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
transport.wireProtocol = "v2"   # 对接仅支持 v1 的旧端可改为 "v1"

[[proxies]]
name = "web"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = 6000
```

校验并启动（先确保本机 `127.0.0.1:8080` 有测试服务运行）：

```sh
rfrps --mode frp verify -c frps.toml
rfrpc --mode frp verify -c frpc.toml
```

```sh
# 终端 1
rfrps --mode frp -c frps.toml
```

```sh
# 终端 2
rfrpc --mode frp -c frpc.toml
```

```sh
# 终端 3，验证转发和客户端状态
curl -fsS http://127.0.0.1:6000/
rfrpc --mode frp -c frpc.toml st -n web
```

> 分机部署时，网关 `bindAddr` 和 `proxyBindAddr` 使用本机可绑定的 IP，客户端 `serverAddr` 填可达的网关地址。使用覆盖网关域名的证书，`transport.tls.serverName` 填该域名，`trustedCaFile` 指向对应的信任证书。两端安全共享 `frp.token`，`gateway.key` 仅留在网关。

## 替换前先核对

将现有线上 frp 的某一端替换为 `rfrp --mode frp` 前，请快速核对以下 6 项安全默认差异：

| 核对项 | 官方 frp v0.72.0 | rfrp `--mode frp` 安全默认行为 |
|---|---|---|
| [隧道 TLS](frp-settings_zh.md#tls) | `frps` 未强制 TLS 时也接受明文连接 | `rfrps` 默认强制 TLS（先确认旧 `frpc` 未设 `transport.tls.enable = false`）；`rfrpc` 需配 CA 才校验网关身份 |
| [OIDC](frp-settings_zh.md#oidc) | 提供 `insecureSkipVerify` 跳过证书校验 | `rfrpc` 拒绝跳过校验，私有 CA 请配 `auth.oidc.trustedCaFile` |
| [管理面板](frp-settings_zh.md#管理入口) | 面板可用明文 HTTP 绑定 `0.0.0.0`；`frpc status` 依赖 Web 端口 | 非回环监听必须配 TLS 与账号密码；`rfrpc st` 默认通过本机 IPC 查询，无需开 Web 端口 |
| [HTTP 路由](frp-examples_zh.md#http-路由) | 追加 `X-Forwarded-For`；HTTP 负载均衡组沿用首成员策略 | `rfrps` 用直连对端 IP 重置 `X-Forwarded-For`，并拒绝同组内认证或头改写冲突的新成员 |
| [XTCP 直连](frp-examples_zh.md#xtcp) | 直连失败可按配置回退 STCP | `rfrpc` 目前通过 IPv4 打洞直连，建议始终配置 `fallbackTo` 回退到 STCP |
| [插件](frp-examples_zh.md#插件) | SOCKS5 仅支持 TCP `CONNECT`，服务端插件可改写注册信息 | SOCKS5 同样仅支持 TCP `CONNECT`。`rfrps` 拒绝服务端插件改写已登录身份、映射名称或类型。 |

## 继续沿用现有配置

如果不方便修改启动命令添加 `--mode frp`，也可以写一个轻量的启动包装文件 `launch.toml`，直接执行 `rfrpc -c launch.toml`（服务端将 `config_file` 换为 `"frps.toml"`）：

```toml
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### 兼容模式的动态映射

在 `frpc.toml` 顶层设置 `store.path = "frpc.store"` 并保证目录可写。要通过 HTTP 管理，还须启用客户端 `webServer` 并设置凭据。查看 [Store 接口与请求路径](frp-settings_zh.md#store)。原生模式的 `store_file` 请使用另一个文件。

### 切回官方程序前的检查

如果你在配置中使用了 `rfrpLocalStatus`、`rfrpBackendCAFile`、`rfrpVhostTLS` 等 rfrp 扩展字段，切回官方 `frpc` / `frps` 前可运行 `--upstream` 只读检查，找出需清理的扩展项：

```sh
rfrpc --mode frp verify --upstream -c frpc.toml
rfrps --mode frp verify --upstream -c frps.toml
```

## frp 功能兼容对照表

[代理与访问端](#代理与访问端) · [客户端插件](#客户端插件) · [认证与传输](#认证与传输) · [流量与配置](#流量与配置) · [管理与扩展](#管理与扩展) · [不支持的功能](#不支持的功能) · [IPv6 与 UDP](#ipv6-与-udp)

以官方 frp v0.72.0 为基准，`--mode frp` 的 **58 项对照中，51 项支持、7 项部分支持**。8 种代理类型均通过 `rfrpc → frps` 与 `frpc → rfrps` 双向替换测试。各项的适用范围和限制见表中说明。

### 代理与访问端

| 编号 | 功能 | 支持情况 | 测试范围 | 说明与注意事项 |
|---|---|---|---|---|
| A01 | [TCP](frp-examples_zh.md#通过-tcp-访问-ssh) | 支持 | 双向替换 | 固定/自动端口、并发流、重连与端口释放。 |
| A02 | [UDP](frp-examples_zh.md#udp-与-dns) | 支持 | 双向替换 | 多来源关联、空报文；大包限制见 [IPv6 与 UDP](#ipv6-与-udp)。 |
| A03 | [HTTP](frp-examples_zh.md#http-路由) | 支持 | 双向替换 | 域名/子域名/路径分流、Basic 认证、头改写与 WebSocket 升级。 |
| A04 | [HTTPS](frp-examples_zh.md#https) | 支持 | 双向替换 | SNI 透传与通配域名。 |
| A05 | [TCPMUX](frp-examples_zh.md#tcpmux) | 支持 | 双向替换 | HTTP CONNECT 共享端口与认证。 |
| A06 | [STCP](frp-examples_zh.md#stcp-与-sudp) | 支持 | 三端互通 | 私有 TCP 中转、跨用户授权与密钥校验。 |
| A07 | [SUDP](frp-examples_zh.md#stcp-与-sudp) | 支持 | 三端互通 | 私有 UDP 中转与来源隔离。 |
| A08 | [XTCP](frp-examples_zh.md#xtcp) | 支持 | 三端互通 | QUIC/KCP IPv4 点对点直连及 `fallbackTo` STCP 回退。 |
| A09 | [NAT 发现与打洞](frp-examples_zh.md#xtcp) | 部分支持 | 三端互通 | STUN 探测与 IPv4 候选打洞（不含 IPv6 打洞）。 |
| A10 | [VirtualNet](frp-examples_zh.md#virtualnet) | 部分支持 | Linux TUN | Linux TUN 已测（macOS 未测，Windows 无 TUN 支持）。 |
| A11 | [SSH 隧道网关](frp-examples_zh.md#ssh-网关) | 部分支持 | OpenSSH | `rfrps` 支持 TCP/HTTP/HTTPS/TCPMUX/STCP，要求无口令主机密钥与无附加选项的公钥行。 |

### 客户端插件

| 编号 | 功能 | 支持情况 | 测试范围 | 说明与注意事项 |
|---|---|---|---|---|
| A12 | [`http2http`](frp-examples_zh.md#客户端插件) | 支持 | 双向替换 | Host 改写、HTTP/1.1 与可选 h2c。 |
| A13 | [`http2https`](frp-examples_zh.md#https) | 支持 | 双向替换 | 可用扩展字段 `rfrpBackendCAFile` 开启后端证书校验。 |
| A14 | [`https2http`](frp-examples_zh.md#https) | 支持 | 双向替换 | 客户端终止 TLS（含 HTTP/2），转 HTTP/h2c 后端。 |
| A15 | [`https2https`](frp-examples_zh.md#https) | 支持 | 双向替换 | 客户端终止 TLS 后再加密回源。 |
| A16 | [`http_proxy`](frp-examples_zh.md#客户端插件) | 支持 | 双向替换 | HTTP、CONNECT 隧道与 Basic 认证。 |
| A17 | [`socks5`](frp-examples_zh.md#客户端插件) | 支持 | 双向替换 | 支持 TCP `CONNECT` 与密码认证（不含 `BIND` / `UDP ASSOCIATE`）。 |
| A18 | [`static_file`](frp-examples_zh.md#静态文件) | 支持 | 双向替换 | 静态目录、Range 断点续传与 Basic 认证。 |
| A19 | [`unix_domain_socket`](frp-examples_zh.md#unix-套接字) | 支持 | Linux | 转发至 Unix 流套接字及 Linux 抽象套接字。 |
| A20 | [`tls2raw`](frp-examples_zh.md#客户端插件) | 支持 | 双向替换 | 客户端终止 TLS 后转发明文流，支持 PROXY v1/v2。 |
| A21 | [`virtual_net`](frp-examples_zh.md#virtualnet) | 支持 | Linux | 经 STCP/XTCP 转发虚拟网段流量。 |

### 认证与传输

| 编号 | 功能 | 支持情况 | 测试范围 | 说明与注意事项 |
|---|---|---|---|---|
| B01 | [登录与断线重连](frp-settings_zh.md#重连与日志) | 支持 | 双向替换 | 自动重连与同会话接管。 |
| B02 | [代理生命周期](frp-settings_zh.md#重载) | 支持 | 双向替换 | 动态注册、撤销与同名重建。 |
| B03 | [工作连接池](frp-settings_zh.md#连接池) | 支持 | 双向替换 | `poolCount` 预热（`rfrpc` 上限 `373`）、按需补充与空闲回收。 |
| B04 | [心跳与超时](frp-settings_zh.md#重连与日志) | 支持 | 双向替换 | Ping/Pong、附加认证与超时重连。 |
| B05 | [TCP 与 yamux 复用](frp-settings_zh.md#传输) | 支持 | 双向替换 | `transport.tcpMux` 开关均已测。 |
| B06 | [KCP](frp-settings_zh.md#传输) | 支持 | 双向替换 | UDP KCP 传输与复用。 |
| B07 | [QUIC](frp-settings_zh.md#传输) | 支持 | 双向替换 | 原生 QUIC TLS 与双向流（不经 `proxyURL`）。 |
| B08 | [WebSocket 与 WSS](frp-settings_zh.md#传输) | 支持 | 双向替换 | `rfrps` 原生接收 WS/WSS。 |
| B09 | [出站代理与自定义 DNS](frp-settings_zh.md#出站代理) | 支持 | 双向替换 | HTTP(S)、SOCKS5、NTLMv2、`http_proxy` 与源 IP 绑定。 |
| B10 | [线路协议 v1](frp-settings_zh.md#传输) | 支持 | 双向替换 | 兼容官方默认 v1 控制与数据编码。 |
| B11 | [线路协议 v2](frp-settings_zh.md#传输) | 支持 | 双向替换 | `transport.wireProtocol = "v2"` 全传输协议互通。 |
| B12 | [UDP 报文编码](#ipv6-与-udp) | 支持 | 双向替换 | v1 单包上限 `7,400` 字节；v2 `binary-v1` 支持至 `65,507` 字节。 |
| B13 | [TLS 与双向 TLS](frp-settings_zh.md#tls) | 支持 | 双向替换 | `rfrps` 默认要求 TLS；支持客户端证书校验。 |
| B14 | [按代理加密与压缩](frp-settings_zh.md#加密与压缩) | 支持 | 双向替换 | `useEncryption` 与 Snappy `useCompression`。 |
| B15 | [Token 认证](frp-settings_zh.md#token) | 支持 | 双向替换 | 登录及 `HeartBeats`、`NewWorkConns` 附加范围。 |
| B16 | [OIDC 认证](frp-settings_zh.md#oidc) | 支持 | 双向替换 | 令牌获取与验签（拒绝 `insecureSkipVerify = true`）。 |
| B17 | [文件与命令凭据源](frp-settings_zh.md#token) | 支持 | 双向替换 | `file` 与 `exec`（命令源需 `--allow-unsafe=TokenSourceExec`）。 |

### 流量与配置

| 编号 | 功能 | 支持情况 | 测试范围 | 说明与注意事项 |
|---|---|---|---|---|
| C01 | [端口分配与 `allowPorts`](frp-settings_zh.md#端口) | 支持 | 双向替换 | 固定端口、`remotePort = 0` 与客户端端口配额。 |
| C02 | [负载均衡组](frp-settings_zh.md#负载均衡) | 支持 | 双向替换 | TCP/HTTP/HTTPS/TCPMUX 分组（`rfrps` 要求 HTTP 同组策略一致）。 |
| C03 | [健康检查](frp-settings_zh.md#健康检查) | 支持 | 双向替换 | TCP/HTTP 探测自动摘除与恢复。 |
| C04 | [带宽限制](frp-settings_zh.md#带宽) | 支持 | 双向替换 | 客户端或服务端限速（`KB`/`MB`）。 |
| C05 | [PROXY 协议来源传递](frp-settings_zh.md#来源地址) | 支持 | 双向替换 | 支持 `v1` / `v2`。 |
| C06 | [用户名、元数据与注解](frp-settings_zh.md#命名与元数据) | 支持 | 双向替换 | `user` 前缀、`metadatas`、`annotations`。 |
| C07 | [多格式配置与 INI 迁移](frp-settings_zh.md#配置文件) | 部分支持 | 两端 | TOML/YAML/JSON 与旧 INI 转换（默认拒绝未知字段）。 |
| C08 | [模板渲染与 `includes`](frp-settings_zh.md#环境变量与拆分文件) | 部分支持 | 两端 | `.Envs`、`parseNumberRangePair` 与 `includes`（不含极冷门 Go `printf` 动词）。 |
| C09 | [目录多实例与 CLI 单代理](frp-settings_zh.md#配置文件) | 支持 | 客户端 | `--config-dir` 与子命令快捷启动。 |
| C10 | [客户端热重载](frp-settings_zh.md#重载) | 支持 | 客户端 | 在线重载代理、访问端、STUN 与 `--dns`。 |
| C11 | [动态 Store](frp-settings_zh.md#store) | 支持 | 客户端 | `store.path` 本地持久化与 API 增删改查。 |
| C12 | [日志轮转与凭据脱敏](frp-settings_zh.md#重连与日志) | 支持 | 两端 | 按天归档清理与字段级报错提示。 |

### 管理与扩展

| 编号 | 功能 | 支持情况 | 测试范围 | 说明与注意事项 |
|---|---|---|---|---|
| D01 | [客户端 CLI](frp-settings_zh.md#状态查询) | 支持 | 客户端 | 状态、重载、停止、`nathole discover`。 |
| D02 | [服务端 CLI 与管理查询](frp-settings_zh.md#状态查询) | 支持 | 网关 | 兼容官方管理 API，另提供 `rfrps status/proxies/conn`。 |
| D03 | [客户端 Web API](frp-settings_zh.md#客户端-web-界面) | 支持 | 客户端 | 状态面板、配置读写、重载与 Store API。 |
| D04 | [网关仪表盘与 API](frp-settings_zh.md#网关仪表盘) | 支持 | 网关 | 内置可视化控制台并兼容官方只读面板 API。 |
| D05 | [流量统计](frp-settings_zh.md#监控) | 支持 | 双向替换 | 按映射与端口累计上下行字节。 |
| D06 | [Prometheus 与诊断](frp-settings_zh.md#监控) | 部分支持 | 两端 | 支持 `/metrics`、`/healthz` 与部分 CPU profile（无 Go 专属堆接口）。 |
| D07 | [服务端 HTTP 管理插件](frp-examples_zh.md#网关插件) | 支持 | 网关 | 支持 6 类回调事件（禁止回调篡改已登录身份或映射类型）。 |
| D08 | [Rust 嵌入式 SDK](frp-settings_zh.md#嵌入式-sdk) | 部分支持 | Rust 宿主 | `Client::start_frp` / `Gateway::load_frp`（要求开启 TLS 与认证）。 |

### 不支持的功能

| 关联项 | 不支持的子项 | 说明与替代方案 |
|---|---|---|
| `A09` | XTCP IPv6 直连打洞 | 当前仅使用 IPv4 打洞候选，IPv6 环境请配 STCP 回退。 |
| `A10` | Windows VirtualNet | Windows 客户端暂无 TUN 虚拟网卡支持。 |
| `A11` | 带附加限制选项的 SSH 公钥行 | `rfrps` 要求干净的标准公钥行，请为 SSH 网关准备独立公钥文件。 |
| `A11` | 在 SSH 代理命令中传 `-t` 或 `--token`（v0.3.1 之后的源码版本） | [使用公钥或在 SSH 密码提示中输入 Token](frp-examples_zh.md#ssh-网关)。配置公钥后不允许密码登录。 |
| `A17` | SOCKS5 `BIND` 与 `UDP ASSOCIATE` | 两端实现都只支持 TCP `CONNECT`。转发 UDP 请用 `udp` 或 `sudp`。 |
| `D06` | Go 运行时 `pprof`（`heap`/`goroutine`/`trace`） | Rust 进程分别返回 `404` / `501`。 |
| `D08` | frp 模式 SDK 的 Web、监控、Store 和 SSH 网关 | 这些功能需使用独立程序。原生 SDK 另有客户端 Store 接口和可选的服务端 SSH 监听。 |

### IPv6 与 UDP

- **多 IP 网关**：frp 兼容模式下若客户端要求从固定 IP 收回包，建议将 `proxyBindAddr` 绑定到具体 IP（或改用支持自动按目的 IP 回包的[原生 UDP 模式](configuration_zh.md#udp-端口映射)）。
- **大包限制**　两端的 `udpPacketSize` 默认为 1500 字节。v1 最大支持 7,400 字节。更大的包需由两端协商 v2 的 `binary-v1` 编码，最高 65,507 字节。见 [UDP 配置示例](frp-examples_zh.md#udp-与-dns)。

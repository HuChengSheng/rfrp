# frp 兼容模式

[中文首页](../README_zh.md) · [English](frp.md) · [映射示例](frp-examples_zh.md) · [配置与运维](frp-settings_zh.md) · [功能兼容对照表](#frp-功能兼容对照表) · [原生配置参考](configuration_zh.md)

本指南使用 **rfrp v0.3.1** 对接 **官方 frp v0.72.0**。只给 Rust 程序加 `--mode frp`，沿用 frp 配置文件，并保持两端的认证、传输和端口设置一致。frp 默认控制端口为 7000。原生模式默认使用 7443，以及独立的 Connection Key、自动证书和 `[[services]]` 配置。

| 计划 | 网关命令 | 客户端命令 |
|---|---|---|
| 只换客户端 | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| 只换网关 | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| 两端都换，沿用 frp 配置 | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

## 替换前先核对

先备份两端的 frp 配置。只替换网关时，客户端仍按原来的 frpc 配置运行。只替换客户端时，请先核对下面的 TLS 和认证选项。

| 核对项 | frp v0.72.0 的行为 | rfrp 兼容模式下的处理 |
|---|---|---|
| [隧道 TLS](frp-settings_zh.md#tls) | frpc 默认开启 TLS。frps 未强制 TLS 时也可接受明文连接。 | rfrps 默认强制 TLS。先检查旧客户端是否设了 `transport.tls.enable = false`。给 rfrpc 配置信任的 CA 和匹配的网关名称。 |
| [OIDC](frp-settings_zh.md#oidc) | frpc 提供跳过令牌端点证书校验的选项。 | rfrpc 拒绝跳过校验。身份服务与网关的 CA 分开配置。 |
| [管理入口](frp-settings_zh.md#管理入口) | 官方面板可用明文 HTTP 监听全部网卡。frpc 状态查询依赖 Web API。 | rfrps 面板绑定非回环地址时要求 TLS 和登录凭据。rfrpc 可不开 Web 端口查询本机状态。 |
| [HTTP 路由](frp-examples_zh.md#http-路由) | frps 会在已有 `X-Forwarded-For` 后追加地址，HTTP 组沿用首个成员的策略。 | rfrps 用直连对端地址设置该头，拒绝同组中策略冲突的新成员。请核对前置代理和组内规则。 |
| [私有服务](frp-examples_zh.md#xtcp) | XTCP 支持直连，失败后可回退到 STCP。 | rfrpc 需要 IPv4 才能尝试 XTCP 直连。无法保证直连时，请配置 STCP 回退。 |
| [插件](frp-examples_zh.md#插件) | 客户端执行本地插件，服务端插件可请求改写注册信息。 | 换客户端时核对 SOCKS5 命令和 HTTPS 后端证书校验。换网关时核对 rfrps 对回调改写字段的限制。 |

首次使用请从[本机示例](#在一台机器上试通)开始。已有部署请查看[替换与回退步骤](#继续沿用现有配置)和 [58 项功能兼容对照表](#frp-功能兼容对照表)。也可对照 [frp v0.72.0 使用示例](https://github.com/fatedier/frp/blob/v0.72.0/README.md#example-usage)查找现有配置。

## 在一台机器上试通

准备 OpenSSL 和监听本机 8080 端口的 HTTP 服务。示例将控制端口与映射端口都绑定到回环地址。分机部署时请修改网关的监听地址和客户端的网关地址，换用匹配实际网关名称的证书，并限制访问来源。

将 [frps.toml](examples/frp/frps.toml) 和 [frpc.toml](examples/frp/frpc.toml) 复制到新建的私有目录，下列命令都在该目录运行。没有现成后端时，可在独立终端运行以下命令，只提供 `public` 子目录中的内容。

```sh
mkdir public
printf 'Hello through frp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
```

先在类 Unix 终端生成测试密钥和短期证书。已有部署沿用原有凭据，请勿覆盖。

```sh
umask 077
set -C  # Do not overwrite an existing token.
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
curl -fsS http://127.0.0.1:6000/
```

示例后端应返回 `Hello through frp`。使用示例配置时，rfrpc 通过本机 IPC 提供状态查询。用启动它的系统账户运行以下任一命令即可查询映射。只替换网关时，可在 Rust 网关运行 `rfrps proxy 6000`。

```sh
rfrpc --mode frp -c frpc.toml st -n web -j
rfrpc status --name web --config=frpc.toml --mode=frp -j
```

排查 XTCP 时，可用 `rfrpc -c frpc.toml nathole -l 127.0.0.1:0 discover --help` 离线查看探测选项。实际探测请使用自己的 STUN 服务和能到达该服务的本机地址。`nathole` 命令中的 `-l` 指定探测套接字。

## 继续沿用现有配置

替换前请备份原始配置、包含文件、凭据和 Store。[配置文件](frp-settings_zh.md#配置文件)一节介绍模板、环境变量和 INI 迁移。使用 OIDC 或外部取令牌命令的部署请先核对[认证](frp-settings_zh.md#认证)。

如需固定兼容版本，可把下面的包装文件保存为 `launch.toml`，运行 `rfrpc -c launch.toml`。网关对应将 `config_file` 改成 `"frps.toml"`，用 `rfrps -c launch.toml` 启动。原始 frp 配置写在被引用的文件里。使用相对路径时，请保持启动目录一致。

```toml
# The wrapper schema and the upstream compatibility target have separate versions.
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### 兼容模式的动态映射

在 `frpc.toml` 顶层配置 `store.path = "frpc.store"`，由兼容模式保留 frp 的 Store 文件格式和管理 API。相对路径基于 `frpc.toml`。使用 `rfrpc --mode frp` 启动时会检查保存位置，写入受限会给出警告，已有的可读取映射仍会加载。请使用[读写目录挂载](docker_zh.md#启动时检查写权限)。原生模式的 `store_file` 使用独立格式，请为两种模式指定不同的文件。

### 切回官方程序前的检查

标准 frp 字段可在两套程序间共用。`rfrpLocalStatus`、`rfrpVhostTLS` 等扩展字段只写入对应 Rust 进程读取的配置。切回 frpc 或 frps 前，对打算使用的**原始配置文件**运行检查。

```sh
rfrpc --mode frp verify --upstream -c frpc.toml
rfrps --mode frp verify --upstream -c frps.toml
```

该命令按 frp v0.72.0 的字段表只读检查。客户端还会检查包含文件、已禁用的映射和 Store 条目。例如，遇到 `main.rfrpLocalStatus` 时，即使值为 `false`，也需要从回退副本移除该字段。遇到 `rfrpBackendCAFile` 之类影响安全的设置，应先安排等效的证书校验。

再用实际的目标程序运行 `frpc verify -c frpc.toml` 或 `frps verify -c frps.toml`。停止被替换的进程，确认端口释放，启动原程序并重试一次真实请求。字段检查无法确认对端身份、路由和后端连通性。

## frp 功能兼容对照表

[代理与访问端](#代理与访问端) · [客户端插件](#客户端插件) · [认证与传输](#认证与传输) · [流量与配置](#流量与配置) · [管理与扩展](#管理与扩展) · [不支持的功能](#不支持的功能) · [IPv6 与 UDP](#ipv6-与-udp)

以 **官方 frp v0.72.0** 为基准，rfrp 在 `--mode frp` 下的 58 个功能项中，**51 项支持，7 项部分支持**。八种代理类型都通过了单独替换客户端和单独替换网关的测试。未改动的功能沿用 v0.2.0 的测试记录。

- **支持**表示可使用表中列出的功能。**部分支持**表示有明确的功能或平台限制。另列的 [6 个不支持的子功能](#不支持的功能)归在对应主项下，不重复计数。 点击功能名可查看对应配置、示例或限制。
- **双向替换**指 `rfrpc → frps` 和 `frpc → rfrps` 两种部署均已测试。**三端**指分别验证了提供端、访问端和网关。客户端插件由客户端执行，替换网关时仍由官方 `frpc` 执行。
- 测试在 Linux amd64 Docker 容器中进行，部分场景另用 Wine 10 运行 Windows GNU x86_64 程序。结果仅覆盖所列场景。**未测**表示没有该场景的专项运行记录，支持情况依据当前实现判断。

### 代理与访问端

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| A01 | [TCP](frp-examples_zh.md#通过-tcp-访问-ssh) | 支持 | 已测 · 双向替换 | 固定端口、并发转发、端口冲突、重连及端口释放。 |
| A02 | [UDP](frp-examples_zh.md#udp-与-dns) | 支持 | 已测 · 双向替换 | 支持多来源、空报文和按来源回包。大包限制见 [IPv6 与 UDP](#ipv6-与-udp)。 |
| A03 | [HTTP](frp-examples_zh.md#http-路由) | 支持 | 已测 · 双向替换 | 按域名、路径和用户分流，支持 Basic 认证、改写请求头及 WebSocket 升级。 |
| A04 | [HTTPS](frp-examples_zh.md#https) | 支持 | 已测 · 双向替换 | 按 SNI 分流，支持通配域名。透传时由后端完成 TLS 握手。 |
| A05 | [TCPMUX](frp-examples_zh.md#tcpmux) | 支持 | 已测 · 双向替换 | 通过 HTTP/1.x CONNECT 共享端口，支持透传与认证。仅设置密码时 rfrps 仍会校验。 |
| A06 | [STCP](frp-examples_zh.md#stcp-与-sudp) | 支持 | 已测 · 三端 | 私有 TCP 中转，验证了跨用户访问、错误密钥拒绝和密钥轮换。 |
| A07 | [SUDP](frp-examples_zh.md#stcp-与-sudp) | 支持 | 已测 · 三端 | 私有 UDP 中转，已验证混合 v1/v2、来源隔离和[倒序回包](#ipv6-与-udp)。 |
| A08 | [XTCP](frp-examples_zh.md#xtcp) | 支持 | 已测 · 三端 | 支持 QUIC、KCP 通过 IPv4 直连。直连失败时按配置回退到 STCP，未设置备用路径时请求可能超时。 |
| A09 | [NAT 发现与打洞](frp-examples_zh.md#xtcp) | 部分支持 | 已测 · 三端 | 已测 STUN 和模式 0–4。使用 IPv4 候选地址，不照搬官方随机端口策略，直连成功率可能不同。 |
| A10 | [VirtualNet 虚拟网络](frp-examples_zh.md#virtualnet) | 部分支持 | 已测 · Linux | Linux TUN 已测 IPv4、IPv6 虚拟地址，底层为 IPv4。macOS 未测，Windows 无 TUN 实现。 |
| A11 | [SSH 隧道网关](frp-examples_zh.md#ssh-网关) | 部分支持 | 已测 · OpenSSH | 独立 rfrps 支持 TCP、HTTP、HTTPS、TCPMUX、STCP。支持 Token 或公钥，不接受加密的主机私钥。 |

### 客户端插件

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| A12 | [`http2http`](frp-examples_zh.md#客户端插件) | 支持 | 已测 · 双向替换 | 转发至 HTTP 后端，已测 Host 改写、HTTP/1.1 和可选 h2c。 |
| A13 | [`http2https`](frp-examples_zh.md#https) | 支持 | 已测 · 双向替换 | 转发至 HTTPS 后端。rfrpc 可用 `rfrpBackendCAFile` 开启后端证书校验。 |
| A14 | [`https2http`](frp-examples_zh.md#https) | 支持 | 已测 · 双向替换 | 在客户端终止 TLS，转发至 HTTP 后端。已测 HTTP/2 请求与 h2c 后端。 |
| A15 | [`https2https`](frp-examples_zh.md#https) | 支持 | 已测 · 双向替换 | 在客户端终止 TLS，再连接 HTTPS 后端。与 `http2https` 一样，默认不校验后端身份。 |
| A16 | [`http_proxy`](frp-examples_zh.md#客户端插件) | 支持 | 已测 · 双向替换 | 已测 HTTP、绝对 HTTPS URL、CONNECT 和 Basic 认证。插件直接连接目标。 |
| A17 | [`socks5`](frp-examples_zh.md#客户端插件) | 支持 | 已测 · 双向替换 | 支持 TCP CONNECT、用户名密码、域名和 IPv4/IPv6。其他命令见[不支持的功能](#不支持的功能)。 |
| A18 | [`static_file`](frp-examples_zh.md#静态文件) | 支持 | 已测 · 双向替换 | 通过 TCP 或 HTTP 映射提供文件，已测范围请求和条件请求。 |
| A19 | [`unix_domain_socket`](frp-examples_zh.md#unix-套接字) | 支持 | 已测 · Linux | 需要 Unix 客户端。已测 TCP、HTTP、HTTPS 到 Unix 流套接字及 Linux 抽象地址。 |
| A20 | [`tls2raw`](frp-examples_zh.md#客户端插件) | 支持 | 已测 · 双向替换 | 客户端完成 TLS 握手后转发明文字节流，支持 PROXY v1/v2。 |
| A21 | [`virtual_net`](frp-examples_zh.md#virtualnet) | 支持 | 已测 · Linux | 通过 STCP 或 XTCP 连接虚拟主机，访问端用 `destinationIP` 指定目标。平台限制同 VirtualNet。 |

### 认证与传输

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| B01 | [登录与重连](frp-settings_zh.md#重连与日志) | 支持 | 已测 · 双向替换 | 已测登录拒绝、断线重连及同一会话的接管。接管会关闭旧会话的连接。 |
| B02 | [代理生命周期](frp-settings_zh.md#重载) | 支持 | 已测 · 双向替换 | 注册、撤销、同名重建、拒绝后重试。撤销入口后已有 TCP 流可继续排空。 |
| B03 | [工作连接与连接池](frp-settings_zh.md#连接池) | 支持 | 已测 · 双向替换 | 已测预热、按需建连、补充和回收。Rust 端的预热目标上限为 373。 |
| B04 | [心跳与超时](frp-settings_zh.md#重连与日志) | 支持 | 已测 · 双向替换 | 已测 Ping/Pong、附加认证、静默超时和恢复。 |
| B05 | [TCP 与流复用](frp-settings_zh.md#传输) | 支持 | 已测 · 双向替换 | `transport.tcpMux` 可选择 yamux 复用或独立连接，均验证了并发流。 |
| B06 | [KCP](frp-settings_zh.md#传输) | 支持 | 已测 · 双向替换 | 已测复用开关、重连及半关闭。独立 KCP 连接半关闭后连续 10 秒无进展会被回收。 |
| B07 | [QUIC](frp-settings_zh.md#传输) | 支持 | 已测 · 双向替换 | 使用 QUIC 自带的 TLS 和双向流。直连 UDP，不经 `transport.proxyURL`。 |
| B08 | [WebSocket 与 WSS](frp-settings_zh.md#传输) | 支持 | 已测 · 双向替换 | rfrps 可直接接收 WSS。对接官方 frps 的 WSS 测试由前置代理终止 TLS 后转发 WS。 |
| B09 | [网关拨号与代理](frp-settings_zh.md#出站代理) | 支持 | 已测 · 双向替换 | 已测自定义 DNS、源地址、`http_proxy` 环境变量、HTTP(S)、SOCKS5 和 NTLMv2。KCP 经代理需专用前端。 |
| B10 | [线路协议 v1](frp-settings_zh.md#传输) | 支持 | 已测 · 双向替换 | 验证了 18 类控制消息的双向编解码、截断输入拒绝和业务转发。 |
| B11 | [线路协议 v2](frp-settings_zh.md#传输) | 支持 | 已测 · 双向替换 | `transport.wireProtocol = "v2"`。TCP、KCP、QUIC、WS、WSS 均有互通记录。 |
| B12 | [UDP 编码](#ipv6-与-udp) | 支持 | 已测 · 双向替换 | v1 上限 7,400 字节。v2 的 `binary-v1` 已测至 65,507 字节，见[报文限制](#ipv6-与-udp)。 |
| B13 | [TLS 与双向 TLS](frp-settings_zh.md#tls) | 支持 | 已测 · 双向替换 | rfrps 默认要求 TLS。rfrpc 需配置 `transport.tls.trustedCaFile` 或启用 `transport.tls.useSystemCa` 才会验证网关身份。 |
| B14 | [代理加密与压缩](frp-settings_zh.md#加密与压缩) | 支持 | 已测 · 双向替换 | 按代理启用加密和 Snappy，四种开关组合均已测。混合部署时 TCP 半关闭后可能收不到最后的回复。 |
| B15 | [Token 认证](frp-settings_zh.md#token) | 支持 | 已测 · 双向替换 | 已测登录、`HeartBeats`、`NewWorkConns` 及凭据错误时的拒绝行为。 |
| B16 | [OIDC](frp-settings_zh.md#oidc) | 支持 | 已测 · 双向替换 | 已验证令牌更新、签名和密钥轮换。rfrps 要求 `iss` 和 `sub` 非空。rfrpc 拒绝跳过证书校验。 |
| B17 | [凭据来源](frp-settings_zh.md#token) | 支持 | 已测 · 双向替换 | 支持文件和外部命令。命令需显式启用 `--allow-unsafe=TokenSourceExec`，Windows 仅限 `.exe`。已测阻塞时退出与回收。 |

### 流量与配置

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| C01 | [端口分配与授权](frp-settings_zh.md#端口) | 支持 | 已测 · 双向替换 | 支持 `allowPorts`、指定端口和自动分配。已测冲突拒绝、释放与复用。 |
| C02 | [代理组与负载均衡](frp-settings_zh.md#负载均衡) | 支持 | 已测 · 双向替换 | 已测 TCP、HTTP、HTTPS、TCPMUX。rfrps 拒绝 HTTP 组内认证或改写策略冲突的新成员。 |
| C03 | [健康检查](frp-settings_zh.md#健康检查) | 支持 | 已测 · 双向替换 | 支持 TCP 和 HTTP 探测、摘除和恢复。HTTP 探测跨源重定向时 rfrpc 会移除自定义请求头。 |
| C04 | [带宽限制](frp-settings_zh.md#带宽) | 支持 | 已测 · 双向替换 | TCP、UDP、HTTP、HTTPS 均已验证在客户端或网关限速。压缩时两端统计的字节数可能不同。 |
| C05 | [来源地址传递](frp-settings_zh.md#来源地址) | 支持 | 已测 · 双向替换 | 支持 PROXY v1/v2。UDP 按来源仅在首包加头，v1 发送 `UNKNOWN`。 |
| C06 | [命名、元数据与注解](frp-settings_zh.md#命名与元数据) | 支持 | 已测 · 双向替换 | 已测用户前缀、`metadatas`、`annotations` 和使用 `serverUser` 跨用户访问。 |
| C07 | [配置文件与校验](frp-settings_zh.md#配置文件) | 部分支持 | 已测 · 两端 | 支持 TOML、YAML、JSON 和旧 INI 迁移。复杂 YAML 键、自定义标签及极大数值处理存在差异。 |
| C08 | [模板与分片](frp-settings_zh.md#环境变量与拆分文件) | 部分支持 | 已测 · 两端 | 已测环境变量、范围函数和 `includes`。未覆盖 Go 模板的全部 `printf` 格式，切片容量也有限制。 |
| C09 | [目录启动与命令行配置](frp-settings_zh.md#配置文件) | 支持 | 已测 · 客户端 | 支持多实例、单代理和访问端命令。配置目录不存在或文件全部无效时 rfrpc 返回退出码 1。 |
| C10 | [客户端热重载](frp-settings_zh.md#重载) | 支持 | 已测 · 客户端 | 可重载代理、访问端和 STUN。用 `rfrpc reload --dns` 更新解析器。登录、传输和管理设置需重启。 |
| C11 | [动态 Store](frp-settings_zh.md#store) | 支持 | 已测 · 客户端 | 支持增删改查。rfrpc 拒绝同类重名条目，持久化需要[可写目录](#兼容模式的动态映射)。 |
| C12 | [日志与错误提示](frp-settings_zh.md#重连与日志) | 支持 | 已测 · 两端 | 已测日志轮转、归档恢复、字段定位及凭据脱敏。错误文本和退出码可能与官方程序不同。 |

### 管理与扩展

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| D01 | [客户端 CLI](frp-settings_zh.md#状态查询) | 支持 | 已测 · 客户端 | 已测状态筛选、重载、停止和 NAT 发现。`rfrpc st`、`rfrpc info` 等为扩展命令。 |
| D02 | [网关运行信息](frp-settings_zh.md#状态查询) | 支持 | 已测 · 网关 | 已测官方管理接口查询。另可用 `rfrps status`、`rfrps proxies`、`rfrps conn` 查看本地状态。 |
| D03 | [客户端 Web 与 API](frp-settings_zh.md#客户端-web-界面) | 支持 | 部分测试 | 已测状态、配置读写、重载和 Store。自定义静态资源受同源脚本策略限制。 |
| D04 | [网关 Web 与 API](frp-settings_zh.md#网关仪表盘) | 支持 | 部分测试 | 已测官方面板的客户端、代理、流量查询及 rfrp 自带的只读控制台。 |
| D05 | [流量统计](frp-settings_zh.md#监控) | 支持 | 已测 · 双向替换 | 已测业务字节数、同名映射重建和归属。工作连接的编码字节数不含外层传输开销。 |
| D06 | [监控与诊断](frp-settings_zh.md#监控) | 部分支持 | 已测 · 两端 | 支持 Prometheus、`/healthz` 和部分 pprof 接口。Linux amd64 已测 CPU 采样和符号查询，见[运行时差异](#不支持的功能)。 |
| D07 | [服务端 HTTP 插件](frp-examples_zh.md#网关插件) | 支持 | 已测 · 网关 | 六种回调均已测。rfrps 拒绝改写已登录身份、工作连接归属，以及注册时的映射名或类型。 |
| D08 | [嵌入式客户端与网关](frp-settings_zh.md#嵌入式-sdk) | 部分支持 | 已测 · Rust 宿主 | 提供 Rust 包 `rfrp-client` 和 `rfrp-server`。两端均要求 TLS，认证使用非空 Token 或 OIDC。客户端还须验证网关证书。 |

### 不支持的功能

| 对应编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| `A09` | XTCP 通过 IPv6 地址打洞 | 不支持 | 未测 | 当前直连候选仅限 IPv4。VirtualNet 的虚拟 IPv6 地址不改变底层协议。 |
| `A10` | Windows 客户端 VirtualNet | 不支持 | 未测 | rfrpc 仅在 Linux 和 macOS 提供 TUN 入口。 |
| `A11` | SSH 授权公钥行中的限制选项 | 不支持 | 已测拒绝 | rfrps 拒绝带选项的公钥行。请为网关单独配置公钥，保留原授权文件的限制。 |
| `A17` | SOCKS5 BIND 与 UDP ASSOCIATE | 不支持 | 已测拒绝 | 已验证插件拒绝这两种命令。转发 UDP 可使用 UDP 或 SUDP 映射。 |
| `D06` | Go 运行时专属诊断 | 不支持 | 已测拒绝 | `heap` 和 `allocs` 接口返回 404。启用诊断后，`goroutine` 和 `trace` 返回 501。 |
| `D08` | frp 模式下嵌入式 SDK 的 Web、监控等功能 | 不支持 | 未测 | 嵌入模式不开放 Web 和监控端口。客户端不启用 Store、VirtualNet，网关不启用 SSH 入口。 |

### IPv6 与 UDP

**网关有多个 IP 时**，如果访问端只接收来自指定地址的回复，请在 frp 模式下把 `proxyBindAddr` 设为该本地 IP。通配监听可能从另一个 IP 回复。使用官方 `frpc` 时，来自同一源 IP 和端口、发往同一网关端口上不同 IP 的请求，在 v1 和 v2 下都可能共用一条 UDP 关联。需要按目标 IP 分开时，参见[原生 UDP 端口映射](configuration_zh.md#udp-端口映射)。

**多网卡的 IPv6 地址。** UDP 和 SUDP 能区分不同网卡上的同名链路本地地址。即使两端都使用 `fe80::a` 和源端口 `45678`，回包也会发给正确的来源。

**大包超时。** 两端的 `udpPacketSize` 应能容纳应用报文。混用 v1 和 v2 时，请按两端都能接收的大小发送。超过任一段限制的包会被丢弃。

若只在连续发送大包时超时，先减小单包大小或降低发送频率。在 Linux 接收端查看 `/proc/net/snmp6` 中的 `Udp6RcvbufErrors` 是否持续增加。混合部署与纯官方 frp 都曾在同时发送 65,507 字节的 SUDP 报文时出现丢包。

## 按功能查阅

| 需求 | rfrp 兼容模式用法 |
|---|---|
| 映射端口或域名 | [SSH 与 TCPMUX](frp-examples_zh.md#通过-tcp-访问-ssh) · [HTTP](frp-examples_zh.md#http-路由) · [DNS](frp-examples_zh.md#udp-与-dns) · [HTTPS](frp-examples_zh.md#https) |
| 限定访问端 | [STCP 与 SUDP](frp-examples_zh.md#stcp-与-sudp) · [XTCP](frp-examples_zh.md#xtcp) · [VirtualNet](frp-examples_zh.md#virtualnet) |
| 调整配置 | [文件与模板](frp-settings_zh.md#配置文件) · [TLS](frp-settings_zh.md#tls) · [传输](frp-settings_zh.md#传输) · [负载均衡](frp-settings_zh.md#负载均衡) |
| 日常运维 | [Web 与 CLI](frp-settings_zh.md#管理入口) · [监控](frp-settings_zh.md#监控) · [重载](frp-settings_zh.md#重载) · [回退](#切回官方程序前的检查) |

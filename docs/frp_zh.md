# frp 兼容模式

[中文首页](../README_zh.md) · [English](frp.md) · [功能兼容对照表](#frp-功能兼容对照表) · [原生配置参考](configuration_zh.md) · [frp v0.72.0 使用说明（英文）](upstream/frp-v0.72.0.md)

有一端仍使用官方程序时，只给 Rust 程序加 `--mode frp`。使用原来的 frp 配置，保持两端的认证、传输和端口设置一致。原生模式的 Connection Key、自动证书及 `[[services]]` 采用另一套协议。原生模式的 7443 和兼容示例中的 7000 都可修改。

| 计划 | 网关命令 | 客户端命令 |
|---|---|---|
| 只换客户端 | `frps -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |
| 只换网关 | `rfrps --mode frp -c frps.toml` | `frpc -c frpc.toml` |
| 两端都换，沿用 frp 配置 | `rfrps --mode frp -c frps.toml` | `rfrpc --mode frp -c frpc.toml` |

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

示例后端应返回 `Hello through frp`。使用 rfrpc v0.2.0 且启用本机状态查询时，以下两种写法查询同一条映射。在另一种替换方向上，可在 Rust 网关运行 `rfrps proxy 6000`。

```sh
rfrpc --mode frp -c frpc.toml st -n web -j
rfrpc status --name web --config=frpc.toml --mode=frp -j
```

排查 XTCP 时，可用 `rfrpc -c frpc.toml nathole -l 127.0.0.1:0 discover --help` 离线查看探测选项。实际探测请使用自己的 STUN 服务和能到达该服务的本机地址。`nathole` 命令中的 `-l` 指定探测套接字。

## 继续沿用现有配置

- 原始 frp 配置支持 TOML、YAML、JSON 及旧 INI。可先通过 `rfrpc help migrate` 或 `rfrps help migrate` 查看 INI 转换选项。迁移前在单独目录保留原配置。
- 需要通过 `rfrpc -c launch.toml` 固定兼容版本时，使用下面的包装文件。网关对应将 `config_file` 改成 `frps.toml` 并用 `rfrps -c launch.toml` 启动。文件内引用的相对路径要按实际运行目录核对。
- 沿用 frp 模式的 Token 或 OIDC。连接密钥与 Web 密码分开。服务端的 `transport.tls.force` 只规定必须使用 TLS，客户端仍需明确信任根和名称。
- **OIDC 令牌端点。** rfrpc v0.2.0 拒绝 `auth.oidc.insecureSkipVerify = true`。请移除此项，为 `auth.oidc.tokenEndpointURL` 填写 HTTPS 地址。若身份服务使用私有 CA，请用 `auth.oidc.trustedCaFile` 指向该 CA 的 PEM 文件。网关证书的信任配置独立放在 `transport.tls` 下。修改后执行 `rfrpc --mode frp verify -c frpc.toml` 校验。
- 验收时先测试一条真实业务请求，再检查 `rfrps proxies`、`rfrps conn` 或原有 frp 管理接口。回退时停止替换的进程，确认端口释放，再恢复相应官方程序与原配置。
- 使用 `tokenSource.type = "exec"` 时，在需要执行该命令的 Rust 进程上添加 `--allow-unsafe=TokenSourceExec`，离线校验时也要带上。校验不会执行命令。若客户端启动时仍在等待凭据，按 Ctrl+C 或发送 SIGTERM 可以取消命令。

```toml
schema_version = 1
mode = "frp"

[compat]
target = "0.72.0"
config_file = "frpc.toml"
```

### 兼容模式的动态映射

在 `frpc.toml` 顶层配置 `store.path = "frpc.store"`，由兼容模式保留 frp 的 Store 文件格式和管理 API。相对路径基于 `frpc.toml`。使用 `rfrpc --mode frp` 启动时会检查保存位置，写入受限会给出警告，已有的可读取映射仍会加载。请使用[读写目录挂载](docker_zh.md#启动时检查写权限)。原生模式的 `store_file` 使用独立格式，请为两种模式指定不同的文件。

## frp 功能兼容对照表

[代理与访问端](#代理与访问端) · [客户端插件](#客户端插件) · [认证与传输](#认证与传输) · [流量与配置](#流量与配置) · [管理与扩展](#管理与扩展) · [不支持的功能](#不支持的功能) · [IPv6 与 UDP](#ipv6-与-udp)

以 **官方 frp v0.72.0** 为基准，rfrp v0.2.0 在 `--mode frp` 下的 58 个功能项中，**51 项支持，7 项部分支持**。八种代理类型都通过了单独替换客户端和单独替换网关的测试。早期版本的支持范围可能不同。

- **支持**表示可使用表中列出的功能。**部分支持**表示有明确的功能或平台限制。另列的 [6 个不支持的子功能](#不支持的功能)归在对应主项下，不重复计数。
- **双向替换**指 `rfrpc → frps` 和 `frpc → rfrps` 两种部署均已测试。**三端**指分别验证了提供端、访问端和网关。客户端插件由客户端执行，替换网关时仍由官方 `frpc` 执行。
- 测试在 Linux amd64 Docker 容器中进行，部分场景另用 Wine 10 运行 Windows GNU x86_64 程序。结果仅覆盖所列场景。**未测**表示没有该场景的专项运行记录，支持情况依据当前实现判断。

### 代理与访问端

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| A01 | TCP | 支持 | 已测 · 双向替换 | 固定端口、并发转发、端口冲突、重连及端口释放。 |
| A02 | UDP | 支持 | 已测 · 双向替换 | 支持多来源、空报文和按来源回包。大包限制见 [IPv6 与 UDP](#ipv6-与-udp)。 |
| A03 | HTTP | 支持 | 已测 · 双向替换 | 按域名、路径和用户分流，支持 Basic 认证、改写请求头及 WebSocket 升级。 |
| A04 | HTTPS | 支持 | 已测 · 双向替换 | 按 SNI 分流，支持通配域名。透传时由后端完成 TLS 握手。 |
| A05 | TCPMUX | 支持 | 已测 · 双向替换 | 通过 HTTP/1.x CONNECT 共享端口，支持透传与认证。仅设置密码时 rfrps 仍会校验。 |
| A06 | STCP | 支持 | 已测 · 三端 | 私有 TCP 中转，验证了跨用户访问、错误密钥拒绝和密钥轮换。 |
| A07 | SUDP | 支持 | 已测 · 三端 | 私有 UDP 中转，已验证混合 v1/v2、来源隔离和[倒序回包](#ipv6-与-udp)。 |
| A08 | XTCP | 支持 | 已测 · 三端 | 支持 QUIC、KCP 通过 IPv4 直连。直连失败时按配置回退到 STCP，未设置备用路径时请求可能超时。 |
| A09 | NAT 发现与打洞 | 部分支持 | 已测 · 三端 | 已测 STUN 和模式 0–4。使用 IPv4 候选地址，不照搬官方随机端口策略，直连成功率可能不同。 |
| A10 | VirtualNet 虚拟网络 | 部分支持 | 已测 · Linux | Linux TUN 已测 IPv4、IPv6 虚拟地址，底层为 IPv4。macOS 未测，Windows 无 TUN 实现。 |
| A11 | SSH 隧道网关 | 部分支持 | 已测 · OpenSSH | 独立 rfrps 支持 TCP、HTTP、HTTPS、TCPMUX、STCP。支持 Token 或公钥，不接受加密的主机私钥。 |

### 客户端插件

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| A12 | `http2http` | 支持 | 已测 · 双向替换 | 转发至 HTTP 后端，已测 Host 改写、HTTP/1.1 和可选 h2c。 |
| A13 | `http2https` | 支持 | 已测 · 双向替换 | 转发至 HTTPS 后端。rfrpc 可用 `rfrpBackendCAFile` 开启后端证书校验。 |
| A14 | `https2http` | 支持 | 已测 · 双向替换 | 在客户端终止 TLS，转发至 HTTP 后端。已测 HTTP/2 请求与 h2c 后端。 |
| A15 | `https2https` | 支持 | 已测 · 双向替换 | 在客户端终止 TLS，再连接 HTTPS 后端。与 `http2https` 一样，默认不校验后端身份。 |
| A16 | `http_proxy` | 支持 | 已测 · 双向替换 | 已测 HTTP、绝对 HTTPS URL、CONNECT 和 Basic 认证。插件直接连接目标。 |
| A17 | `socks5` | 支持 | 已测 · 双向替换 | 支持 TCP CONNECT、用户名密码、域名和 IPv4/IPv6。其他命令见[不支持的功能](#不支持的功能)。 |
| A18 | `static_file` | 支持 | 已测 · 双向替换 | 通过 TCP 或 HTTP 映射提供文件，已测范围请求和条件请求。 |
| A19 | `unix_domain_socket` | 支持 | 已测 · Linux | 需要 Unix 客户端。已测 TCP、HTTP、HTTPS 到 Unix 流套接字及 Linux 抽象地址。 |
| A20 | `tls2raw` | 支持 | 已测 · 双向替换 | 客户端完成 TLS 握手后转发明文字节流，支持 PROXY v1/v2。 |
| A21 | `virtual_net` | 支持 | 已测 · Linux | 通过 STCP 或 XTCP 连接虚拟主机，访问端用 `destinationIP` 指定目标。平台限制同 VirtualNet。 |

### 认证与传输

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| B01 | 登录与重连 | 支持 | 已测 · 双向替换 | 已测登录拒绝、断线重连及同一会话的接管。接管会关闭旧会话的连接。 |
| B02 | 代理生命周期 | 支持 | 已测 · 双向替换 | 注册、撤销、同名重建、拒绝后重试。撤销入口后已有 TCP 流可继续排空。 |
| B03 | 工作连接与连接池 | 支持 | 已测 · 双向替换 | 已测预热、按需建连、补充和回收。Rust 端的预热目标上限为 373。 |
| B04 | 心跳与超时 | 支持 | 已测 · 双向替换 | 已测 Ping/Pong、附加认证、静默超时和恢复。 |
| B05 | TCP 与流复用 | 支持 | 已测 · 双向替换 | `transport.tcpMux` 可选择 yamux 复用或独立连接，均验证了并发流。 |
| B06 | KCP | 支持 | 已测 · 双向替换 | 已测复用开关、重连及半关闭。独立 KCP 连接半关闭后连续 10 秒无进展会被回收。 |
| B07 | QUIC | 支持 | 已测 · 双向替换 | 使用 QUIC 自带的 TLS 和双向流。直连 UDP，不经 `transport.proxyURL`。 |
| B08 | WebSocket 与 WSS | 支持 | 已测 · 双向替换 | rfrps 可直接接收 WSS。对接官方 frps 的 WSS 测试由前置代理终止 TLS 后转发 WS。 |
| B09 | 网关拨号与代理 | 支持 | 已测 · 双向替换 | 已测自定义 DNS、源地址、`http_proxy` 环境变量、HTTP(S)、SOCKS5 和 NTLMv2。KCP 经代理需专用前端。 |
| B10 | 线路协议 v1 | 支持 | 已测 · 双向替换 | 验证了 18 类控制消息的双向编解码、截断输入拒绝和业务转发。 |
| B11 | 线路协议 v2 | 支持 | 已测 · 双向替换 | `transport.wireProtocol = "v2"`。TCP、KCP、QUIC、WS、WSS 均有互通记录。 |
| B12 | UDP 编码 | 支持 | 已测 · 双向替换 | v1 上限 7,400 字节。v2 的 `binary-v1` 已测至 65,507 字节，见[报文限制](#ipv6-与-udp)。 |
| B13 | TLS 与双向 TLS | 支持 | 已测 · 双向替换 | rfrps 默认要求 TLS。rfrpc 需配置 `transport.tls.trustedCaFile` 或启用 `transport.tls.useSystemCa` 才会验证网关身份。 |
| B14 | 代理加密与压缩 | 支持 | 已测 · 双向替换 | 按代理启用加密和 Snappy，四种开关组合均已测。混合部署时 TCP 半关闭后可能收不到最后的回复。 |
| B15 | Token 认证 | 支持 | 已测 · 双向替换 | 已测登录、`HeartBeats`、`NewWorkConns` 及凭据错误时的拒绝行为。 |
| B16 | OIDC | 支持 | 已测 · 双向替换 | 已验证令牌更新、签名和密钥轮换。rfrps 要求 `iss` 和 `sub` 非空。rfrpc [拒绝跳过证书校验](#继续沿用现有配置)。 |
| B17 | 凭据来源 | 支持 | 已测 · 双向替换 | 支持文件和外部命令。命令需显式启用 `--allow-unsafe=TokenSourceExec`，Windows 仅限 `.exe`。已测阻塞时退出与回收。 |

### 流量与配置

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| C01 | 端口分配与授权 | 支持 | 已测 · 双向替换 | 支持 `allowPorts`、指定端口和自动分配。已测冲突拒绝、释放与复用。 |
| C02 | 代理组与负载均衡 | 支持 | 已测 · 双向替换 | 已测 TCP、HTTP、HTTPS、TCPMUX。rfrps 拒绝 HTTP 组内认证或改写策略冲突的新成员。 |
| C03 | 健康检查 | 支持 | 已测 · 双向替换 | 支持 TCP 和 HTTP 探测、摘除和恢复。HTTP 探测跨源重定向时 rfrpc 会移除自定义请求头。 |
| C04 | 带宽限制 | 支持 | 已测 · 双向替换 | TCP、UDP、HTTP、HTTPS 均已验证在客户端或网关限速。压缩时两端统计的字节数可能不同。 |
| C05 | 来源地址传递 | 支持 | 已测 · 双向替换 | 支持 PROXY v1/v2。UDP 按来源仅在首包加头，v1 发送 `UNKNOWN`。 |
| C06 | 命名、元数据与注解 | 支持 | 已测 · 双向替换 | 已测用户前缀、`metadatas`、`annotations` 和使用 `serverUser` 跨用户访问。 |
| C07 | 配置文件与校验 | 部分支持 | 已测 · 两端 | 支持 TOML、YAML、JSON 和旧 INI 迁移。复杂 YAML 键、自定义标签及极大数值处理存在差异。 |
| C08 | 模板与分片 | 部分支持 | 已测 · 两端 | 已测环境变量、范围函数和 `includes`。未覆盖 Go 模板的全部 `printf` 格式，切片容量也有限制。 |
| C09 | 目录启动与命令行配置 | 支持 | 已测 · 客户端 | 支持多实例、单代理和访问端命令。配置目录不存在或文件全部无效时 rfrpc 返回退出码 1。 |
| C10 | 客户端热重载 | 支持 | 已测 · 客户端 | 可重载代理、访问端和 STUN。用 `rfrpc reload --dns` 更新解析器。登录、传输和管理设置需重启。 |
| C11 | 动态 Store | 支持 | 已测 · 客户端 | 支持增删改查。rfrpc 拒绝同类重名条目，持久化需要[可写目录](#兼容模式的动态映射)。 |
| C12 | 日志与错误提示 | 支持 | 已测 · 两端 | 已测日志轮转、归档恢复、字段定位及凭据脱敏。错误文本和退出码可能与官方程序不同。 |

### 管理与扩展

| 编号 | 功能 | 支持情况 | 测试情况 | 适用范围与注意事项 |
|---|---|---|---|---|
| D01 | 客户端 CLI | 支持 | 已测 · 客户端 | 已测状态筛选、重载、停止和 NAT 发现。`rfrpc st`、`rfrpc info` 等为扩展命令。 |
| D02 | 网关运行信息 | 支持 | 已测 · 网关 | 已测官方管理接口查询。另可用 `rfrps status`、`rfrps proxies`、`rfrps conn` 查看本地状态。 |
| D03 | 客户端 Web 与 API | 支持 | 部分测试 | 已测状态、配置读写、重载和 Store。自定义静态资源受同源脚本策略限制。 |
| D04 | 网关 Web 与 API | 支持 | 部分测试 | 已测官方面板的客户端、代理、流量查询及 rfrp 自带的只读控制台。 |
| D05 | 流量统计 | 支持 | 已测 · 双向替换 | 已测业务字节数、同名映射重建和归属。工作连接的编码字节数不含外层传输开销。 |
| D06 | 监控与诊断 | 部分支持 | 已测 · 两端 | 支持 Prometheus、`/healthz` 和部分 pprof 接口。Linux amd64 已测 CPU 采样和符号查询，见[运行时差异](#不支持的功能)。 |
| D07 | 服务端 HTTP 插件 | 支持 | 已测 · 网关 | 六种回调均已测。rfrps 拒绝改写已登录身份、工作连接归属，以及注册时的映射名或类型。 |
| D08 | 嵌入式客户端与网关 | 部分支持 | 已测 · Rust 宿主 | 提供 Rust 包 `rfrp-client` 和 `rfrp-server`。两端均要求 TLS，认证使用非空 Token 或 OIDC。客户端还须验证网关证书。 |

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

**链路本地地址。** 两条独立 IPv6 链路上的发送方都使用 `fe80::a` 和源端口 `45678`。UDP 和 SUDP 均能按网卡区分来源，后端倒序回复时，报文也能返回正确的发送方。

**大包突发仍可能丢包。** 两条链路同时发送 65,507 字节的 SUDP 报文时，混合部署和纯官方 frp 都出现过接收队列溢出。IPv6 分片已成功重组，但 Linux 的 `Udp6RcvbufErrors` 增加，后端少收到一包。复验只调整测试发送顺序，等后端收到首包后再发第二包，仍等两包到齐才倒序回复。5 种部署各测 3 轮，另做 6 组纯官方对照，168 次回显全部通过。测试未重发报文，也未调整生产程序的套接字或系统缓冲区。

**部署建议。** 两端按业务报文大小配置 `udpPacketSize`。实际容量还受线路编码、地址头和帧大小限制。混用 v1/v2 时，超出下一段容量的报文会被丢弃。若仅在大包突发时超时，可先减小单包大小并检查接收端 `/proc/net/snmp6` 中的 `Udp6RcvbufErrors` 是否持续增加。

## 按功能查阅

| 需求 | 对应的 frp 说明 |
|---|---|
| UDP、HTTP、自定义域名、HTTPS | [UDP 示例](upstream/frp-v0.72.0.md#forward-dns-query-requests) · [HTTP 示例](upstream/frp-v0.72.0.md#accessing-internal-web-services-with-custom-domains-in-lan) · [HTTPS](upstream/frp-v0.72.0.md#enable-https-for-a-local-https-service) |
| 私有服务、访问端和直连 | [STCP](upstream/frp-v0.72.0.md#expose-your-service-privately) · [XTCP](upstream/frp-v0.72.0.md#p2p-mode) |
| 认证与传输 | [Token 与 OIDC](upstream/frp-v0.72.0.md#authenticating-the-client) · [TLS](upstream/frp-v0.72.0.md#tls) · [QUIC](upstream/frp-v0.72.0.md#support-quic-protocol) |
| 路由和后端 | [负载均衡](upstream/frp-v0.72.0.md#load-balancing) · [健康检查](upstream/frp-v0.72.0.md#service-health-check) · [客户端插件](upstream/frp-v0.72.0.md#client-plugins) |

随附的上游说明介绍 frp 自身的功能。rfrp 使用自己的控制台和诊断接口，不模拟 Go 运行时。对于实际部署，请核对目标版本、所需插件和平台。

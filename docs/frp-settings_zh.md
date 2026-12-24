# frp 兼容模式配置与运维

[English](frp-settings.md) · [单端替换指南](frp_zh.md) · [映射示例](frp-examples_zh.md) · [功能对照表](frp_zh.md#frp-功能兼容对照表)

[frps.toml](examples/frp/frps.toml) 供 frps 或 `rfrps --mode frp` 使用，[frpc.toml](examples/frp/frpc.toml) 供 frpc 或 `rfrpc --mode frp` 使用。以下是对[本机示例](frp_zh.md#在一台机器上试通)的分项修改，字段名以 frp v0.72.0 为准。修改已有字段时直接替换原值。TOML 顶层字段写在所有表头之前。

| 任务 | 章节 |
|---|---|
| 维护客户端配置 | [格式与拆分](#配置文件) · [端口范围](#端口范围) · [重载](#重载) · [回退](frp_zh.md#切回官方程序前的检查) |
| 查看运行状态 | [网关和客户端界面](#管理入口) · [Store](#store) · [状态查询](#状态查询) · [Prometheus](#监控) |
| 保护隧道 | [Token](#认证) · [OIDC](#oidc) · [TLS](#tls) · [加密与压缩](#加密与压缩) |
| 选择连接方式 | [端口](#端口) · [TCP、KCP 与 QUIC](#传输) · [出站代理](#出站代理) · [预热](#连接池) |
| 管理后端 | [带宽](#带宽) · [分组](#负载均衡) · [健康检查](#健康检查) · [来源地址](#来源地址) |

## 配置文件

兼容模式读取 TOML、YAML、JSON 和旧 INI。新文件建议使用 TOML。用 `rfrpc help migrate` 或 `rfrps help migrate` 查看 INI 转换方法。切回 frpc v0.72.0 前，含 `http2http`、`tls2raw` 的旧 INI 配置请先转成现代格式。转换后校验文件，并核对展开后的映射名。

**解析差异**　rfrp 默认拒绝未知字段。复杂 YAML 键、自定义标签、超大数字及部分 Go 模板格式化操作可能有差异。优先使用简单字符串键和十进制端口。可用 `verify --upstream` 核对[官方字段范围](frp_zh.md#切回官方程序前的检查)。

### 环境变量与拆分文件

删除 frpc.toml 原有的示例映射，在顶层增加 `includes = ["routes/*.toml"]`。在主文件旁创建 `routes/web.toml`，内容如下。为校验、启动和重载进程设置环境变量 `GUIDE_PORT=6000`。

```toml
[[proxies]]
name = "guide"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8080
remotePort = {{ .Envs.GUIDE_PORT }}
```

请将 `GUIDE_PORT` 设为十进制端口号，模板表达式外不加引号。主文件和分片中的映射名称不能重复。登录、传输和 Web 设置放在主文件中。若要运行多个独立客户端，请将完整配置放在单独目录，用 `rfrpc verify --mode frp --config-dir clients` 校验。

### 命名与元数据

在顶层设置 `user = "lab"` 后，名为 `web` 的映射在网关显示为 `lab.web`。跨用户访问时，访问端填写 `serverUser = "lab"` 和 `serverName = "web"`，并核对提供端的 `allowUsers`。`clientID` 标识客户端实例，登录凭据由 `auth` 指定。

要标记客户端，在 `frpc.toml` 顶层设置 `metadatas.site = "east"`。要标记单条映射，在对应的 `[[proxies]]` 下设置该字段或添加 `annotations.owner = "ops"`。请勿填写密钥。

### 端口范围

要映射连续三个后端，将网关 `allowPorts` 改为 `[{ start = 6000, end = 6002 }]`，用下面的模板替换示例映射。展开后的端口逐个检查。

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

第一组将网关 6000 转到本地 8080。放通端口范围前先确认三条映射的名称及目标。

## 管理入口

### 网关仪表盘

为网关进程设置随机的 `GUIDE_WEB_PASS` 环境变量。将以下内容加入 frps.toml 并重启网关，在该主机打开 `http://127.0.0.1:7500/`。

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7500
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_WEB_PASS }}"
```

**网关差异**　frps 允许面板以 HTTP 监听非回环地址。rfrps 要求先配置 `webServer.tls.certFile`、`webServer.tls.keyFile` 和非空登录凭据，再改为非回环地址。管理证书独立于隧道证书。rfrps 提供自己的只读控制台并保留兼容的 frp API。迁移自动化脚本前请核对[管理接口覆盖范围](frp_zh.md#管理与扩展)。

### 客户端 Web 界面

需要通过本机管理 API 操作配置和重载时，单独设置 `GUIDE_CLIENT_PASS`，在 frpc.toml 顶层增加以下配置。启动后访问 `http://127.0.0.1:7400/`。只允许受信任的主机发送管理请求。

```toml
webServer.addr = "127.0.0.1"
webServer.port = 7400
webServer.user = "ops"
webServer.password = "{{ .Envs.GUIDE_CLIENT_PASS }}"
```

**客户端差异**　官方 frpc 提供管理界面。rfrpc 内置页面用于查看映射状态、XTCP 路径和报文计数，写入配置和 Store 请用 API。rfrpc 的明文 HTTP 管理入口仅允许回环地址。远程监听应配置 TLS 和登录凭据。自定义 `webServer.assetsDir` 页面需遵守脚本同源限制。

### Store

在 `frpc.toml` 顶层设置 `store.path = "frpc.store"`。相对路径以主配置目录为准，请确保运行用户可读写该目录。启用客户端 Web 后，下列命令会提示输入密码。输出可能包含敏感配置，请妥善保管。

```sh
curl -fsS -u ops http://127.0.0.1:7400/api/store/proxies
curl -fsS -u ops http://127.0.0.1:7400/api/store/visitors
```

对集合执行 POST 创建条目，对指定名称的条目执行 PUT 或 DELETE 更新或删除。启用的 Store 条目优先于配置文件中同类同名的条目。删除覆盖项可能让文件里的原映射恢复。rfrpc 拒绝同一集合内的重名条目。删除后请核对生效的目标。详见[存储与权限](frp_zh.md#兼容模式的动态映射)。

顶层 `start` 列表非空时，主文件、包含文件和 Store 都按此名单筛选。新映射可能已保存，却因不在名单中而没有启动。要单独停用某条映射或访问端，建议让 `start` 保持为空，在对应条目设置 `enabled = false`。

### 状态查询

官方 `frpc status -c frpc.toml` 依赖 Web API。使用单个配置文件且未开启 `webServer.port` 时，rfrpc 默认通过同一系统账户的本机 IPC 查询状态。在相应 Rust 进程所在的主机执行命令。

```sh
rfrpc st --mode frp -c frpc.toml -n web -j
rfrps status
rfrps proxy 6000
rfrps conn -p 6000
```

**仅 rfrpc**　`rfrpLocalStatus = false` 关闭本机 IPC。设为 `true` 要求启用 IPC，不能同时启用 Web 监听。配置改坏后可用 `rfrpc st --local --mode frp -c frpc.toml` 查询仍在运行且启用 IPC 的客户端。

### 重载

先启用客户端 Web 监听。校验修改后的文件，重载后查询对应映射，再发一次真实请求。

```sh
rfrpc --mode frp verify -c frpc.toml
rfrpc reload --mode frp -c frpc.toml
rfrpc st --mode frp -c frpc.toml -n web
```

| 修改项 | rfrpc 生效方式 |
|---|---|
| 映射、访问端、STUN 设置 | 重载客户端。 |
| `dnsServer` | 重载时加 `--dns`。新查询使用新解析器，以域名配置的 UDP/SUDP 后端会重启。 |
| 登录、隧道传输或管理监听 | 重启客户端。即使映射重载成功，这些设置也要等重启才生效。 |

**站点证书续期**　与 frpc 相同，文件重载时 rfrpc 会为配置未变的 `https2http`、`https2https` 映射重新读取 `crtPath` 和 `keyPath`。相同路径的新证书和私钥不匹配时，程序可保留原证书并记录警告。即使重载成功，也应新建一次 TLS 连接核对实际证书。

### 重连与日志

| 现象 | 设置或检查方法 |
|---|---|
| 客户端先于网关启动 | `loginFailExit` 默认为 `true`。首次登录失败也要重试时，设置 `loginFailExit = false`。会话已建立后掉线，rfrpc 会自动重连。 |
| 看不到心跳 | `rfrpc hb --mode frp -c frpc.toml` 查看应用层心跳，`rfrpc ka --mode frp -c frpc.toml` 单独查看 yamux 保活。关闭 TCP 复用时，rfrpc 默认心跳间隔 30 秒，超时 90 秒。 |
| 映射消失 | 运行 `rfrpc info --mode frp -c frpc.toml`，再查看映射状态和健康探测。同名映射可重新注册，请在网关核对当前归属。 |
| 收集日志 | 两端设置 `log.to = "console"` 和 `log.level = "info"`。如需写文件，为不同进程指定各自的可写路径，用 `log.maxDays` 设置保留天数。Rust 端的日志措辞和退出码可能与 frp 不同，脚本建议读取结构化状态。 |

## 监控

要接入 Prometheus，在 frps.toml 增加独立监听。用 `GUIDE_METRICS_PASS` 设置单独的随机密码。frpc.toml 也支持 `metricsServer`，同机运行时请换端口。

```toml
metricsServer.addr = "127.0.0.1"
metricsServer.port = 7501
metricsServer.user = "monitor"
metricsServer.password = "{{ .Envs.GUIDE_METRICS_PASS }}"
```

```sh
curl -fsS -o /dev/null -w '%{http_code}\n' http://127.0.0.1:7501/healthz
curl -fsS -u monitor http://127.0.0.1:7501/metrics
```

- `/healthz` 在监听器响应时匿名返回 200。判断映射是否可用还要探测业务入口。
- 在 `metricsServer` 中单独设置采集凭据和 TLS。使用旧选项 `enablePrometheus` 时，指标通过 `webServer` 提供。面板最多显示七天流量，重启后清零。需要长期记录时请定期采集。
- **客户端指标差异**　官方 frpc 输出 Go 运行时指标。rfrpc 输出 Rust 进程指标和 `rfrp_sudp_active_sources` 等 SUDP 来源计数。迁移前请核对引用 `go_*` 的监控面板。
- **运行时差异**　诊断使用 `metricsServer.pprofEnable`，默认关闭。frp v0.72.0 仍保留旧诊断选项，rfrp 拒绝 `webServer.pprofEnable = true`，提供部分 CPU 采样和符号查询接口。Go 堆与分配快照返回 404。启用诊断后，goroutine 和 trace 请求返回 501。见[平台覆盖范围](frp_zh.md#不支持的功能)。
## 认证

### Token

Token 是默认认证方式。本机示例使用共享密钥。新部署请按[本机测试](frp_zh.md#在一台机器上试通)在私有目录生成一次 `frp.token`，把同一个值安全地交给另一端。以下示例在**两端**都增加两项可选的认证范围。

```toml
auth.method = "token"
auth.tokenSource.type = "file"
auth.tokenSource.file.path = "frp.token"
auth.additionalScopes = ["HeartBeats", "NewWorkConns"]
```

| 来源 | 用法和限制 |
|---|---|
| 内联 | 用 `auth.token` 替换两行 `auth.tokenSource`。共享密钥请勿提交到版本库。 |
| 文件 | rfrp 在启动时从不超过 64 KiB 的普通文件读取共享 Token。轮换时安排两端协同重启。 |
| 命令 | 使用 `auth.tokenSource.type = "exec"` 时，执行凭据程序的 Rust 进程须显式指定 `--allow-unsafe=TokenSourceExec`。`verify` 也要带此参数，校验时不会执行命令。Windows 限 `.exe`。 |

可选的 `additionalScopes` 为登录以外的心跳和新工作连接增加认证。两端应设置相同的范围。rfrpc 启动时若在等待凭据程序，可按 Ctrl+C 或发送 SIGTERM 取消。

### OIDC

替换两端的 Token 配置。以下模板用于已有的身份服务。按身份服务提供的信息填写签发方、受众、令牌地址和客户端凭据。启动客户端前设置 `GUIDE_OIDC_SECRET`。

```toml
# frps.toml
auth.method = "oidc"
auth.oidc.issuer = "https://id.example.org"
auth.oidc.audience = "guide-tunnel"
```

```toml
# frpc.toml
auth.method = "oidc"
auth.oidc.clientID = "guide-agent"
auth.oidc.clientSecret = "{{ .Envs.GUIDE_OIDC_SECRET }}"
auth.oidc.audience = "guide-tunnel"
auth.oidc.tokenEndpointURL = "https://id.example.org/oauth2/token"
# For a private issuer CA, uncomment and set the correct path.
# auth.oidc.trustedCaFile = "identity-ca.pem"
```

**迁移差异**　官方 frpc 有 `auth.oidc.insecureSkipVerify` 选项。rfrpc 拒绝 `true`。请移除此项，使用 HTTPS 令牌端点，私有 CA 通过 `auth.oidc.trustedCaFile` 指定 PEM 文件。`transport.tls.trustedCaFile` 负责网关证书。rfrps 要求令牌中的 `iss` 和 `sub` 非空。若用 `auth.oidc.tokenSource` 直接提供外部令牌，移除客户端凭据模式的字段。

### TLS

| 连接 | 网关设置 | 客户端设置 |
|---|---|---|
| TLS 并验证网关 | 设置 `transport.tls.force = true`，在 `transport.tls` 下填写网关自己的 `certFile` 和 `keyFile`。 | 开启 TLS，`transport.tls.serverName` 填证书内的名称。设置 `transport.tls.trustedCaFile` 或 `transport.tls.useSystemCa = true`。 |
| 双向 TLS | 另设 `transport.tls.trustedCaFile`，信任签发客户端证书的 CA。此时客户端必须提供证书。 | 另配客户端自己的 `transport.tls.certFile` 和 `transport.tls.keyFile`。两端私钥分别保管。 |

**网关差异**　frps v0.72.0 未设置客户端 CA 时默认也接受明文 TCP。rfrps 默认强制 TLS。两个客户端默认都开启 TLS。缺少信任来源时，rfrpc 会警告尚未验证网关身份。兼容模式增加双向 TLS 后，仍保留 Token 或 OIDC 登录配置。可参考[可运行的证书示例](frp_zh.md#在一台机器上试通)。

### 加密与压缩

将以下选项写在客户端**映射内部**。隧道 TLS 设置保留在顶层。业务类型改为 `http` 不会改变隧道 TLS。

```toml
transport.useEncryption = false
transport.useCompression = true
```

这两个开关默认均关闭，分别为该映射启用额外加密和 Snappy 压缩。STCP 和 SUDP 的提供端和访问端要保持一致。兼容模式请使用上述布尔值。若应用在发送完毕后关闭写入并继续等候回复，请先验证混合部署能否收到完整回复。

## 端口

- **控制与业务监听**　`bindAddr`、`bindPort` 指定网关控制入口，`proxyBindAddr` 指定业务映射的监听地址。[示例网关](examples/frp/frps.toml)均限制在回环地址。
- **端口授权**　`allowPorts = [{ single = 6000 }, { start = 6100, end = 6199 }]` 允许在这些端口上固定映射或自动分配。TCP、UDP 映射设置 `remotePort = 0` 后，从状态查询实际分配的端口。`maxPortsPerClient` 限制每个客户端占用的端口数。
- **端口复用**　地址和端口均相同时，rfrps 允许 `vhostHTTPPort` 或 `vhostHTTPSPort` 共用控制入口。HTTPS 与 TCP 隧道共用时，客户端设 `transport.tls.disableCustomTLSFirstByte = false`，让网关区分隧道 TLS 与浏览器的 ClientHello。前置设备若处理掉这个标记，请先分端口部署。

## 传输

**TCP 多路复用**　`transport.tcpMux` 默认为 `true`，对整个客户端生效。需要独立 TCP 连接时，两端都设置 `transport.tcpMux = false`。兼容模式不支持按服务设置 `multiplex`。如需选择线路版本，在 `frpc.toml` 中设置 `transport.wireProtocol = "v1"` 或 `"v2"`。

| 路径 | 网关 frps.toml | 客户端 frpc.toml | 注意事项 |
|---|---|---|---|
| TCP | `bindPort = 7000` | `serverPort = 7000`、`transport.protocol = "tcp"` | 默认路径。 |
| KCP | `kcpBindPort = 7001` | `serverPort = 7001`、`transport.protocol = "kcp"` | 放通 UDP 7001。rfrp 的独立 KCP 流半关闭后，连续 10 秒无进展会过期。 |
| QUIC | `quicBindPort = 7002` | `serverPort = 7002`、`transport.protocol = "quic"` | 放通 UDP 7002。QUIC 使用自身的 TLS 与流。 |
| WebSocket | TCP 监听 | `transport.protocol = "websocket"` 或 `"wss"` | rfrps 可直接接受 WSS。与官方 frps 的已测组合由前置代理终止 TLS 后转发 WS。 |

### 出站代理

frpc.toml 顶层设置 `transport.proxyURL = "http://127.0.0.1:3128"` 可通过正向代理访问网关。rfrpc 优先读取显式非空值，随后查找小写环境变量 `http_proxy`。地址要带端口，支持 `http`、`https`、`socks5` 和 `ntlm`。QUIC 直接发送 UDP。KCP 代理路径需要适配的前置服务。同名的 `http_proxy` **客户端插件**用于向访问端提供代理服务。

### 连接池

需要为短连接预留更多工作连接时，分别在网关和客户端设置以下字段。请将它们放在第一个 TOML 表头之前。

| 文件 | 字段 | 默认值 | 示例 |
|---|---|---|---|
| `frps.toml` | `transport.maxPoolCount` | `5` | `transport.maxPoolCount = 5` 限制每个客户端最多预留 5 条。 |
| `frpc.toml` | `transport.poolCount` | `1` | `transport.poolCount = 2` 请求预留 2 条。rfrpc 最多接受 `373`。 |

兼容模式中，rfrp 两端的这两个字段填 `0` 时均使用各自的默认值。请勿在此处使用原生模式的 `pool_count`。

## 带宽

在某条映射内加入以下字段。限速值使用 `KB` 或 `MB` 后缀。用 `"client"` 或 `"server"` 选择限速位置，默认为 `"client"`。开启压缩后两端统计的字节数可能不同。

```toml
transport.bandwidthLimit = "2MB"
transport.bandwidthLimitMode = "client"
```

## 负载均衡

为参与分流的客户端设置相同的随机 `GUIDE_GROUP`。用下面的块替换示例映射。增加第二个成员时使用另一个名称，例如 `guide-b`，指向另一个后端。远端端口、组名与组密钥保持一致。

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

**网关差异**　TCP、HTTP、HTTPS 和 TCPMUX 分组均有实测。HTTP 组中，frps v0.72.0 沿用首个成员的访问与请求头策略。rfrps 会拒绝规则冲突的新成员。加入前请核对域名、路径、组密钥、认证、Host 改写和请求响应头规则。为各后端设置不同响应，便于确认流量分配。

### 健康检查

上面的 TCP 探测只检查后端能否建立连接。检查应用是否就绪时，将 `healthCheck.type` 改为 `"http"`，增加 `healthCheck.path = "/ready"`，让该路径返回 2xx。连续失败达到阈值后撤下映射，探测恢复后重新注册。

**重定向差异**　在同主机跨端口跳转的对照中，frpc v0.72.0 仍转发配置的探测头。rfrpc 在协议、主机或端口变化时移除这些头。如果最终地址依赖认证，可能返回 401 或 403。建议提供同源健康端点，并运行 `rfrpc st guide-a -H --mode frp -c frpc.toml` 核对结果。

### 来源地址

HTTP 见[转发头](frp-examples_zh.md#http-路由)。后端 TCP 服务支持 PROXY 协议时，可在映射内设置 `transport.proxyProtocolVersion = "v2"`。先让后端启用解析，避免将额外头部当成业务数据。rfrpc 也支持 `"v1"`。对于 UDP，每个来源只在首个报文附加头部，v1 会报告 `UNKNOWN`。

## 嵌入式 SDK

使用 `rfrp-client` 的 `Client::start_frp` 或 `rfrp-server` 的 `Gateway::load_frp` 读取兼容配置。网关加载后还要运行 `gateway.serve_network()` 才会接受连接。参见[客户端示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/README_zh.md#运行-frp-兼容示例)和[网关示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/server/README_zh.md#运行-frp-兼容示例)。两者都要求 TLS 和非空 Token 或 OIDC，客户端还要验证网关证书。请使用不含 Web 与监控监听的配置副本。嵌入客户端不启用 Store 和 VirtualNet，嵌入网关不启用 SSH 入口。需要这些功能时使用独立进程。

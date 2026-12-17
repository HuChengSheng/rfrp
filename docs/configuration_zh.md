# rfrp 0.1.1 原生模式配置参考

[中文首页](../README_zh.md) · [English](configuration.md) · [安装与命令行](usage_zh.md) · [Docker](docker_zh.md) · [frp 兼容模式](frp_zh.md)

在网关使用 **`rfrps.toml`**，在内网服务一侧使用 **`rfrpc.toml`**。客户端主动连接网关，网关监听已授权的 TCP 端口。访问者通过应用本身的协议访问该端口。需要 UDP、域名路由、STCP、XTCP 或与官方 frp 对接时，请看 [frp 兼容配置](frp_zh.md)。

[网关](#网关) · [客户端](#客户端) · [端口映射](#端口映射) · [插件](#插件) · [传输](#传输) · [认证](#连接密钥与-tls) · [设备授权](#设备授权) · [仪表盘](#管理页面与凭据) · [日志](#日志) · [重载](#重载)

## 运行示例

自动生成配置请看[快速开始](../README_zh.md#快速开始)。手动配置时，将带英文注释的 [rfrps.toml](examples/rfrps.toml) 和 [rfrpc.toml](examples/rfrpc.toml) 放入**新建的私有目录**。这组示例仅供本机访问。下面的命令直接下载同一组文件。早期压缩包未附带的示例可从主分支获取。

```sh
mkdir -m 700 rfrp-local && cd rfrp-local
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/examples
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"
# Create a fresh key once. Exclusive creation protects an existing key.
umask 077
python3 -c "import secrets; open('connection.key', 'x').write(secrets.token_urlsafe(32))"
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

在该目录分终端运行以下命令。可以使用现有的 8080 HTTP 服务，也可按示例单独提供一个空目录。不要将存放密钥的目录用作网站根目录。

```sh
# Terminal 1. Skip if you already have an app on 8080.
mkdir public && python3 -m http.server 8080 --bind 127.0.0.1 --directory public
# Terminal 2
rfrps -c rfrps.toml
# Terminal 3
rfrpc -c rfrpc.toml
# Terminal 4
rfrps proxies -p 6000
curl -fsS http://127.0.0.1:6000/
```

分机部署时，把**同一份**密钥安全地交给两端。将网关 `listen` 设为客户端能访问的接口，将客户端 `server` 改为该网关地址和端口。通过 `proxy_bind` 单独控制谁能使用映射服务。连接密钥用于隧道两端认证，业务应用需要自己的访问控制。

## 配置文件选择

- `-c FILE` 加载已有文件。不带参数时，两端分别在工作目录查找与程序同名的 `.toml`、`.yaml`、`.yml` 或 `.json`。有多个候选文件时用 `-c` 选择。空文件、不可读文件和非法配置会导致启动失败。目录应归运行用户或 root 所有，且其他用户不可写。
- 没有配置时，网关首次运行生成 `rfrps.toml`。客户端执行 `rfrpc -s HOST -m 6000:8080`，注册成功后生成 `rfrpc.toml`。快捷覆盖和保存使用 TOML。原生配置使用 UTF-8，最大 4 MiB，拒绝未知字段。
- 顶层字段必须放在第一个表头之前。表格中的 `auth.method` 指 `[auth]` 下的 `method`。每个 `[[services]]` 都开始一条新映射。凭据、证书和静态目录的相对路径从配置文件所在目录解析。日志路径从进程工作目录解析。

| 两端顶层字段 | 默认值 | 说明 |
|---|---|---|
| `schema_version` | `1` | 整数。当前原生配置仅支持版本 1。 |
| `mode` | `"native"` | `"frp"` 用于包含 `[compat]` 的[启动文件](frp_zh.md)。直接读取官方格式时用 `--mode frp`。 |

## 网关

[rfrps.toml](examples/rfrps.toml) · [设备证书示例](examples/mtls/rfrps.toml)

| 顶层字段 | 默认值 | 示例与作用 |
|---|---|---|
| `listen` | `"0.0.0.0:7443"` | 控制与工作连接共用的 TCP 监听地址。填写本机 IP 和端口，例如 `"[::]:7443"`。 |
| `proxy_bind` | `"0.0.0.0"` | 只填 IP。`"127.0.0.1"` 让所有映射仅供本机程序访问，例如本机反向代理。 |
| `gateway_ca_file` | 未设置 | 双向 TLS 下用于验证网关证书的签发 CA 文件，适合网关与设备使用不同 CA。 |
| `auto_reload_tls` | `false` | 仅双向 TLS。约每 5 秒检查原证书路径。名称、信任根和签发 CA 集合不变且到期时间更晚才自动切换。 |
| `disconnect_on_device_expiry` | `false` | 仅双向 TLS。设为 `true` 时设备证书到期会断开已有会话。新握手始终校验证书有效期。 |
| `accept_backend_reports` | `false` | 要求显式 `[tls]`。允许接收具体 TCP 服务的内网目标上报，仅在运维人员需要时开启。 |
| `grants` | `[]` | 设备授权表数组。空列表不会授权设备。Token 模式下省略。 |

## 客户端

[rfrpc.toml](examples/rfrpc.toml) · [设备证书示例](examples/mtls/rfrpc.toml)

| 顶层字段 | 默认值 | 示例与作用 |
|---|---|---|
| `server` | 必填 | 网关地址，例如 `"edge.example.net:7443"` 或 `"[::1]:7443"`。只有 `-s` 快捷参数会补全省略的端口。 |
| `client_id` | Token 必填 | 稳定标识，1–64 个 ASCII 字母、数字、点、下划线或连字符。快捷启动自动生成，每个客户端应唯一。设备授权模式省略。 |
| `server_name` | `server` 的主机部分 | 文件证书或双向 TLS 模式下用于校验证书的 DNS 名称或 IP。自动证书使用内置名称。明文模式省略。 |
| `local_status` | `true` | 允许同一运行用户在本机查询状态和实例信息。 |
| `local_reload` | `false` | 依赖 `local_status`。允许本机重载目标地址。快捷方式保存新配置时启用。 |
| `dynamic_services` | `false` | 依赖 `local_reload`。允许增删服务、换端口和修改服务压缩策略。快捷方式保存新配置时启用。 |
| `dynamic_plugins` | `false` | 依赖 `local_reload`。允许修改插件类型、凭据和参数。添加服务时同时启用 `dynamic_services`。 |
| `dynamic_pool` | `false` | 依赖 `local_reload`。允许客户端重载预热连接请求数。 |
| `dynamic_pool_limit` | `false` | 接受网关在线调整预热上限，所有在线客户端都需开启。 |
| `dynamic_compression` | `false` | 接受网关在线修改压缩策略，所有在线客户端都需开启。 |
| `dynamic_ports` | `false` | 开启后未授权端口进入暂停状态。默认未授权端口会使整批注册失败。恢复设备授权可重新启用对应端口。 |
| `reload_ca_on_reconnect` | `false` | 仅双向 TLS。重新登录前重读 CA 文件，读取失败则稍后重试。 |
| `auto_renew_device` | `false` | 仅双向 TLS。接收并安装经验证的新设备证书后重连，需要可写的证书位置。 |
| `services` | `[]` | 每个会话最多 64 条映射。空列表不开放业务端口。 |

## 端口映射

在 `rfrpc.toml` 中重复使用 `[[services]]`。表中的两种端口写法每条服务只选一种。

| 字段 | 默认值 | 说明 |
|---|---|---|
| `services.name` | 必填 | 会话内唯一，1–128 个 UTF-8 字节，不含控制字符。可用 `rfrpc status web` 按名称查看。 |
| `services.type` | `"tcp"` | 当前唯一原生映射类型。HTTP 桥接插件也运行在 TCP 之上。 |
| `services.listen` | 与 `port` 二选一 | `":6000"` 申请网关的 6000 端口。监听 IP 由 `proxy_bind` 决定。 |
| `services.port` | 与 `listen` 同义 | 整数 `6000` 或字符串 `":6000"`。端口范围 1–65535，会话内唯一且必须获授权。 |
| `services.target` | 直连 TCP 和桥接必填 | 从客户端访问的目标，例如 `"127.0.0.1:8080"` 或 `"[::1]:8080"`。静态文件和正向代理省略。 |
| `services.compression` | 继承 | `"auto"`、`"on"` 或 `"off"`。显式填写会覆盖客户端默认值。 |
| `services.compressible` | `false` | 可压缩的公开文本可设为 `true`。避免压缩混有密钥和外部输入的数据。 |
| `services.report_backend` | `false` | 仅直连 TCP，要求显式 `[tls]`。网关需同时开启 `accept_backend_reports`，开启后可能暴露内网目标地址。 |
| `services.plugin` | 无 | 每个服务至多一个插件表，归属最近的 `[[services]]`。 |

## 插件

从下面选择**一个**示例替换客户端的 `[[services]]` 段。示例共用同一个网关端口，请保持网关入口仅监听回环地址。

### HTTP 桥接

```toml
[[services]]
name = "web"
listen = ":6000"
target = "127.0.0.1:8080"

[services.plugin]
# Accept HTTP on the public side and connect to an HTTP origin.
type = "http2http"
host_header_rewrite = "app.example.net"
# Re-evaluate the target for each request on a persistent connection.
target_per_request = true

[services.plugin.request_headers]
X-Forwarded-By = "rfrpc"
```

| `services.plugin.type` | 访问者 → 客户端 | 客户端 → 后端 | 客户端所需证书文件 |
|---|---|---|---|
| `http2http` | HTTP | HTTP | 无 |
| `http2https` | HTTP | HTTPS | 可选 `ca_file` |
| `https2http` | HTTPS | HTTP | `cert_file` + `key_file` |
| `https2https` | HTTPS | HTTPS | `cert_file`、`key_file`，可选 `ca_file` |

插件名中的 `2` 表示协议转换方向。HTTPS 入口由客户端终止 TLS，证书需要覆盖访问者使用的域名。访问 HTTPS 后端时，`target` 的主机名应与后端证书匹配。

| `[services.plugin]` 下的字段 | 默认值 | 作用 |
|---|---|---|
| `cert_file`、`key_file` | HTTPS 入口必填 | PEM 格式的访问者证书链和匹配的私钥。HTTP 入口省略两项。 |
| `enable_http2` | HTTPS 入口为 `true` | 允许通过 ALPN 协商 HTTP/2。HTTP 入口不能填写。 |
| `backend_http2` | `false` | 使用 HTTP/2 访问后端，需后端支持。 |
| `ca_file` | 系统根证书 | HTTPS 后端专用的 PEM 信任根，HTTP 后端省略。 |
| `host_header_rewrite` | 空 | 改写 Host，如 `"app.example.net"`，不改变拨号地址。 |
| `request_headers` | 空表 | 字符串键值对。Host 使用上一项设置。拒绝 Content-Length、Upgrade 等消息分帧和连接控制头。 |
| `target_per_request` | `false` | 依赖 `local_reload = true`。重载目标后，已有 HTTP 连接上的新请求使用新后端，在途请求仍由原后端处理。 |

### 静态文件

```toml
[[services]]
name = "docs"
port = 6000

[services.plugin]
type = "static_file"
# Create public/index.html beside the client configuration.
root = "public"
strip_prefix = "docs"
list_directory = false
# Set both credentials together if the site needs HTTP Basic authentication.
# user = "reader"
# password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
```

`services.plugin.root` 必须是已有目录。上例把 `/docs/index.html` 映射到 `public/index.html`。`strip_prefix` 默认为空，填写相对 URL 前缀，首尾不要加斜杠，路径段不能为 `.` 或 `..`。`list_directory` 默认 `false`。`user` 和 `password` 默认均为空，设置时需成对填写，用户名不能包含冒号。密钥不能放在 `root` 内。

### HTTP 与 SOCKS5 正向代理

```toml
[[services]]
name = "restricted"
listen = ":6000"

[services.plugin]
# Change to "socks5" for a SOCKS5 TCP proxy. Omit services.target.
type = "http_proxy"
user = "operator"
password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
allow_targets = ["127.0.0.1:8080", "[::1]:8080"]
max_connections = 16
```

启动前替换示例密码，将代理限制在可信网络。访问者到网关的链路可能暴露密码。隧道加密仅覆盖 rfrpc 与 rfrps 之间的连接。

| `[services.plugin]` 下的字段 | 默认值 | 作用 |
|---|---|---|
| `type` | 必填 | `"http_proxy"` 或 `"socks5"`。两种都需要凭据。 |
| `user`、`password` | 必填 | 均不能为空。HTTP 用户名不能含冒号。SOCKS5 两项各限 1–255 字节。 |
| `allow_targets` | 必填 | 非空 IP 与端口列表。域名解析结果也需命中列表。拒绝通配地址和端口 0。 |
| `max_connections` | `64` | 允许 1–65535 个并发连接。 |
| `ca_file` | 系统根证书 | 仅 `http_proxy`，用于绝对 HTTPS URL 的证书验证。CONNECT 透传 TLS。 |

## 传输

| 两端字段 | 默认值 | 可选值 |
|---|---|---|
| `transport.protocol` | `"tcp"` | 原生 0.1.1 只接受 TCP。 |
| `transport.encryption` | `"required"` | 使用 TLS 1.3。`"off"` 需要两端显式配置 SCRAM，并移除 `[tls]` 和 `[auth]`。 |
| `transport.pool_count` | 网关 `4`，客户端 `1` | 整数 0–16。两端取较小值作为每个客户端的空闲工作连接上限。0 表示仅按需建连。 |
| `transport.compression` | `"auto"` | `"auto"`、`"on"`、`"off"`。作用于新工作连接。 |

### 压缩

行是服务覆盖后实际使用的客户端策略，列是网关策略。“已标记”表示 `compressible = true`。协商开启 Zstandard 后，小于 1 KiB 的数据块、压缩无收益的数据块或压缩器忙时仍可直接传输原始块。

| 客户端 / 网关 | `auto` | `on` | `off` |
|---|---|---|---|
| `auto` | 仅已标记 | 已标记则开启，否则拒绝 | 关闭 |
| `on` | 开启 | 开启 | 拒绝 |
| `off` | 关闭 | 拒绝 | 关闭 |

## 连接密钥与 TLS

两端必须选择同一方案。`[auth]` 与设备授权互斥。切换认证方式需要重启。

| 方案 | 网关 | 客户端 |
|---|---|---|
| 共享连接密钥 | `[auth]` | `client_id` + `[auth]` |
| 密钥与自备证书 | `[auth]` 和文件模式 `[tls]` | `client_id`、`[auth]` 和文件模式 `[tls]` |
| 双向 TLS | `[tls]` + `[[grants]]` | `[tls]` |
| 明文 SCRAM | `encryption = "off"` + `[[grants]]` | `encryption = "off"` + `[scram]` |

| 字段 | 要求或默认值 | 示例与说明 |
|---|---|---|
| `auth.method` | 写了 `[auth]` 就必填 | 原生模式唯一取值为 `"token"`。 |
| `auth.token_file` | 与 `token` 二选一 | `"connection.key"`。普通文件内仅放一行密钥，末尾可有 LF 或 CRLF，不能用符号链接。 |
| `auth.token` | 与 `token_file` 二选一 | 直接填写网关生成的连接密钥。此时整份配置都需保密。 |
| `auth.allow_ports` | 仅网关，`["1024-65535"]` | 最多 1024 个字符串，例如 `["6000", "6010-6015"]`。端口 1–65535，范围含两端。`[]` 全部拒绝。控制端口及启用的管理页端口保留，还需确保业务端口未被占用。 |
| `tls.mode` | 双向 TLS 省略 | 仅 Token 自备证书时两端填 `"file"`。使用 Token 自动证书时，两端省略整个 `[tls]`。 |
| `tls.cert_file` | PEM | 本端证书链。双向 TLS 两端都填，Token 文件模式仅网关填写。 |
| `tls.key_file` | PEM | 与 `cert_file` 匹配的私钥，只保留在对应主机。 |
| `tls.ca_file` | PEM | 双向 TLS 用于验证对端。Token 文件模式仅客户端填写，与 `use_system_ca = true` 二选一。 |
| `tls.use_system_ca` | `false` | Token 文件模式客户端使用系统信任根，启用时省略 `ca_file`。 |

连接密钥由 32 字节安全随机数编码为 43 个无填充 Base64URL 字符。Token 模式在控制和工作连接上使用绑定 TLS 1.3 的 SCRAM-SHA-256-PLUS。持有同一密钥的客户端共享信任范围和端口权限。轮换密钥需同步更换两端凭据并重启。

**Unix 文件权限**。检查对象是实际存放密钥的文件。使用 `auth.token` 时检查配置本身，使用 `auth.token_file` 时检查它指向的文件。自动生成的配置仍使用 `0600`。v0.1.0 只允许属主访问。从 v0.1.1 开始，进程能读取文件时，按下表处理。

| 权限示例 | v0.1.1 启动行为 |
|---|---|
| `0600`、`0400` | 推荐用于私有凭据。 |
| `0640`、`0440` | 正常启动，无警告。只授权给可信用户组。 |
| `0644`、`0444` | 正常启动。其他用户可能读到密钥，命令行启动时提醒一次。 |
| `0660`、`0666`、`0777` | 拒绝加载，防止同组或其他用户篡改密钥。 |

自动发现还会检查工作目录和配置文件的属主。由宿主机上的其他用户管理可信配置时，可以用 `-c` 显式指定文件。服务进程需要文件的读取权限，以及容器内路径上各级目录的执行权限。详见 [Docker 挂载权限](docker_zh.md#挂载文件)。

自动 TLS 在网关内存中生成有效期 90 天的证书和私钥，每小时检查一次，剩余 30 天时轮换。重启会重新签发。客户端不保存证书或指纹，换证不会更换连接密钥。

### 自备网关证书

保留 `[auth]`，在 `rfrps.toml` 中追加以下内容。

```toml
[tls]
mode = "file"
cert_file = "gateway.crt"
key_file = "gateway.key"
```

如果拨号地址与证书名称不同，在 `rfrpc.toml` 的顶层设置 `server_name = "gateway.example.net"`，再加入下表。使用公共 CA 时将 `ca_file` 换成 `use_system_ca = true`。替换这些证书文件后重启。

```toml
[tls]
mode = "file"
ca_file = "issuer.pem"
```

## 设备授权

按设备授权时，使用[双向 TLS 网关](examples/mtls/rfrps.toml)和[双向 TLS 客户端](examples/mtls/rfrpc.toml)替换 Token 示例。以下单机练习使用新建的私有目录和 `edge.test` 证书，生产部署需换成真实网关名称。

```sh
umask 077
# On the offline issuer
rfrps id init --server-name edge.test --out issuer
# On the client
rfrpc id req --name studio --out device
# On the issuer, replace CSR_DIGEST with the independently verified DER SHA-256.
rfrps id issue --ca issuer --csr device/agent.csr --csr-sha256 CSR_DIGEST --name studio --ports 6000 --out issued
```

1. 只把 `agent.csr` 交给签发端，通过独立可信渠道核对 `id req` 输出的 64 位十六进制摘要。`ca-key.pem` 离线保管，`agent-key.pem` 留在设备。
2. 把 `issuer/gateway.pem`、`issuer/gateway-key.pem` 和 `issuer/ca.pem` 放在网关配置旁。把 `issued/grant.toml` **完整追加一次**到网关配置。无授权时设备无法接入。
3. 将 `issued/agent.pem`、`issued/ca.pem` 放在设备私钥和客户端配置旁。按实际授权路径执行 `rfrpc id check -c rfrpc.toml --grant issued/grant.toml`。启动前校验两端配置。

| `[[grants]]` 字段 | 填写规则 |
|---|---|
| `name` | 唯一、1–128 字节，无控制字符。身份工具要求 1–63 个 ASCII 字母、数字、点、连字符或下划线，首字符为字母或数字。 |
| `ports` | 必填的非空整数数组，例如 `[6000, 6001]`，取值 1–65535。 |
| `fingerprint` | 双向 TLS 设备叶证书的 SHA-256，64 位十六进制，不能重复授权同一指纹。直接使用签发结果。 |
| `previous_fingerprint` | 续签交付期间的旧设备证书指纹。 |
| `previous_der` | 签发工具生成的旧证书编码。 |
| `renewal_der` | 新证书编码。三个续签字段需与新指纹一起使用，或全部省略。 |
| `verifier_file` | 仅明文 SCRAM，使用此项时不填 `fingerprint`。 |

在签发端查看 `rfrps id renew-device --help`。到续签期后用生成的 `renewal.toml` 替换旧授权，重载授权表。交付期间保持设备名和端口不变。客户端需预先启用 `auto_renew_device = true`。安装并重连后，改用新的 `grant.toml` 结束交付。

### 明文 SCRAM

**业务数据将以明文传输。** 仅在有独立保护的网络使用。用 `rfrps id scram --name studio --ports 6000 --out credentials` 生成凭据。两端移除 `[auth]`、`[tls]`，在 `[transport]` 下设置 `encryption = "off"`。网关追加 `grant.toml`，将 `verifier.json` 放在配置旁。客户端省略 `client_id`、`server_name`，增加以下表。

```toml
[scram]
# Match the gateway grant. Transfer only the generated password to the client.
username = "studio"
password_file = "password.txt"
```

`scram.username` 使用与 `client_id` 相同的字符规则。`scram.password_file` 存放 32–512 个非空格可打印 ASCII 字节，可带末尾换行。限制文件读取权限。每个凭据文件最大 4096 字节。生成的验证文件是 JSON，包含 `salt`（12–64 字节）、`iterations`（4096–262144）、`stored_key` 和 `server_key`（各 32 字节）。二进制字段以 Base64 编码。

## 管理页面与凭据

自动初始化在 [127.0.0.1:7500](http://127.0.0.1:7500/) 创建管理页，生成 `admin` 密码并保存加盐哈希。仅首次初始化时可用 `rfrps --no-web` 跳过。手写网关配置省略 `[web]` 就不会启动管理页。若需本机管理页，添加以下表并**替换密码**。

```toml
[web]
enabled = true
listen = "127.0.0.1:7500"
user = "admin"
password = "REPLACE_WITH_A_UNIQUE_ADMIN_PASSWORD"
session_minutes = 720

# Optional read-only account. Use a different username and password.
[web.viewer]
user = "auditor"
password = "REPLACE_WITH_A_DIFFERENT_PASSWORD"
```

| 字段 | 默认值 | 说明 |
|---|---|---|
| `web.enabled` | 有表时 `true` | 设为 `false` 关闭监听。 |
| `web.listen` | 有表时必填 | IP 和非零端口，禁用时也需填写地址。非回环监听必须使用 HTTPS 和管理凭据。 |
| `web.user` | 空 | 管理员用户名，不能包含冒号。Token 模式必须提供用户名和密码或哈希。 |
| `web.password` | 空 | 管理员明文密码。保护配置文件，与 `password_hash` 互斥。 |
| `web.password_hash` | 未设置 | 带盐 Argon2id v19，内存 19456–65536 KiB、迭代 2–6、并行度 1–4。不能同时配置 `web.viewer`。 |
| `web.viewer.user`、`web.viewer.password` | 无只读账号 | 两项必填。用户名、密码均需与管理员不同。管理员必须使用 `web.user` 和 `web.password`。 |
| `web.session_minutes` | `720` | 从登录开始计时，范围 1–10080 分钟。自动刷新不续期，重启使全部会话失效。 |
| `web.cert_file`、`web.key_file` | 未设置 | 同时给出两个 PEM 路径启用管理 HTTPS，和隧道证书分开。 |

打开 `/` 或 `/console/`。连接密钥与管理密码分开。记住用户名仅保存名称。同一来源一分钟内连续登录失败 8 次后，请等待一分钟再试。反向代理应保留原始 Host、协议和 Origin。

对于带 `password_hash` 的自动生成 TOML，运行 `rfrps admin reset -c rfrps.toml` 并重启网关。非交互初始化和重置分别把凭据写入 `.rfrps-bootstrap` 和 `.rfrps-admin-reset`。请私下领取并移除临时副本。使用 `web.password` 时直接修改受保护的配置文件并重启。

## 日志

省略 `[log]` 时保留普通进程输出。任一端添加该表即可启用结构化事件。使用 `run_id` 和 `flow_id` 关联两端记录，修改日志设置后重启。

```toml
[log]
# This path is relative to the working directory. Use "console" in containers.
to = "logs/gateway.jsonl"
level = "info"
format = "json"
max_days = 7
```

| 字段 | 默认值 | 说明 |
|---|---|---|
| `log.to` | `"console"` | 控制台或可写文件路径。两端使用不同文件。 |
| `log.level` | `"info"` | `trace`, `debug`, `info`, `warn`, `error` |
| `log.format` | `"json"` | `"json"` 每行一个对象，`"text"` 输出键值对。 |
| `log.max_days` | `3` | 按天归档后的保留天数。`0` 使用 3 天，负值关闭过期清理。 |

## 重载

客户端必须在**启动时**开启相应开关。修改原配置，先校验，再预览，最后用返回的编号应用。本机命令需使用运行服务的同一用户。预览失效时重新核对。

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload -c rfrpc.toml --dry-run -j
# Replace PREVIEW_ID with the ID returned by this client.
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
rfrpc status -c rfrpc.toml
```

| 修改内容 | 生效方式 |
|---|---|
| 仅客户端目标地址 | `local_reload`。已有连接通常仍使用原目标。 |
| 服务增删、端口或压缩 | 额外开启 `dynamic_services`。移除服务会断开它的活动连接。把旧端口转给其他服务时先释放再分配。 |
| 客户端预热数或插件 | 分别额外开启 `dynamic_pool` 或 `dynamic_plugins`。改变插件策略可能关闭在途连接。 |
| 网关设备授权 | `rfrps reload grants --dry-run -j`。移除设备或变更凭据将断开该设备。 |
| 网关预热上限或压缩 | `rfrps reload pool --dry-run -j` 或 `rfrps reload comp --dry-run -j`，一次只改一类策略。 |
| 双向 TLS 文件 | `rfrps reload tls --dry-run -j`。移除受信任的设备 CA 或使用 `--reconnect` 会断开所有设备。 |
| 其他启动设置 | 重启相应程序，包括网关地址、共享密钥、Token 端口策略、管理凭据和权限开关。 |

在网关将 `--dry-run` 换成 `--if-preview ID`，编号取自 `data.previewId`。用 `rfrps info -j` 和 `rfrps proxies` 核对结果。超时可能发生在修改生效之后，重试或恢复备份前先检查运行状态。

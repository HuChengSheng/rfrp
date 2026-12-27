# rfrp 原生模式配置参考

[中文首页](../README_zh.md) · [English](configuration.md) · [安装与命令行](usage_zh.md) · [Docker](docker_zh.md) · [配置示例](examples/README_zh.md) · [frp 兼容模式](frp_zh.md)

在公网服务器（网关）配置 **`rfrps.toml`**，在内网机器配置 **`rfrpc.toml`**。如果不想手写配置，可直接按首页[快速开始](../README_zh.md#快速开始)自动生成；对接官方 `frps` / `frpc` 请改看 [frp 兼容配置](frp_zh.md)。

> 本页适用于 **v0.3.1** 原生模式，请保证网关与客户端版本一致（升级步骤见[升级与回退](usage_zh.md#升级与回退)）。

| 你想配置什么 | 跳转到对应章节 |
|---|---|
| 最简配置与两台机器部署 | [运行示例](#运行示例) · [改为两台主机](#将示例改为两台主机) · [网关顶层字段](#网关) · [客户端顶层字段](#客户端) |
| 密钥、多用户权限与证书 | [连接密钥与 TLS](#连接密钥与-tls) · [多用户隧道账户](#隧道账户) · [自备证书](#自备网关证书) · [mTLS 设备授权](#设备授权) · [OIDC](#原生-oidc-和外部凭据命令) |
| TCP 与 UDP 端口转发 | [端口映射字段](#端口映射) · [连续端口](#连续端口映射) · [自动分配端口](#自动分配端口) · [UDP 端口映射](#udp-端口映射) |
| 域名分流、HTTPS 与负载均衡 | [共享 HTTP/HTTPS 端口](#共享-http-和-https-端口) · [TCPMUX](#共享-tcp-入口) · [负载均衡与健康检查](#负载均衡与健康检查) · [内置后端](#内置后端) · [带宽限制](#带宽限制) |
| 不开放公网端口 / SSH 接入 | [私有 TCP 和 UDP](#私有-tcp-和-udp) · [虚拟网络 VNET](#虚拟网络) · [OpenSSH 反向转发](#ssh-反向转发) |
| 隧道协议、代理与压缩 | [传输配置](#传输) · [TCP 多路复用](#tcp-多路复用) · [QUIC](#quic) · [WebSocket/WSS](#websocket-与-wss) · [出站代理](#出站代理) · [压缩](#压缩) |
| 动态增删、热重载与监控 | [分片与环境变量](#分片配置与环境变量) · [Store 动态映射](#持久化动态映射) · [配置热重载](#重载) · [仪表盘](#管理页面与凭据) · [Prometheus](#prometheus-指标) · [日志](#日志) |

---

## 运行示例

以下示例只监听本机 `127.0.0.1`，可在单台机器上安全体验（想一键跑通 TCP + UDP + Store，也可直接运行[本机演示脚本](examples/README_zh.md#运行本机演示)）。确保两个程序都在 `PATH` 中。以下命令下载 v0.3.1 标签下的模板。使用本地源码时，可直接按[示例索引](examples/README_zh.md#三步跑通最简配置模板)复制工作树中的文件。

```sh
umask 077
mkdir -m 700 rfrp-local && cd rfrp-local || exit 1
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"

# 生成共享连接密钥并校验配置
openssl rand -base64 32 > connection.key
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

分终端启动测试 Web 服务、网关与客户端：

```sh
# 终端 1：准备一个监听 8080 的本地页面（若已有 8080 服务可跳过）
mkdir public && printf 'Hello through rfrp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
```

```sh
# 终端 2：启动服务端
rfrps -c rfrps.toml
```

```sh
# 终端 3：启动客户端
rfrpc -c rfrpc.toml
```

```sh
# 终端 4：验证转发
curl -fsS http://127.0.0.1:6000/
```

### 将示例改为两台主机

部署到真实服务器（假设网关公网 IP 为 `203.0.113.10`）时，把同一份 `connection.key` 安全拷贝到两端配置目录，并修改以下字段：

| 文件 | 字段 | 修改示例 | 说明 |
|---|---|---|---|
| `rfrps.toml` | `listen` | `"0.0.0.0:7443"` | 允许内网客户端接入网关隧道端口（防火墙放通 TCP `7443`）。 |
| `rfrps.toml` | `proxy_bind` | `"0.0.0.0"` | 对外监听映射端口（若仅给本机 Nginx 反代，保持 `"127.0.0.1"`）。 |
| `rfrps.toml` | `[auth].allow_ports` | `["6000"]` | 只允许客户端申请指定的网关端口。 |
| `rfrpc.toml` | `server` | `"203.0.113.10:7443"` | 填写公网网关 IP 或域名。 |
| `rfrpc.toml` | `[[services]].port` | `6000` | 对外暴露的网关端口（与 `listen = ":6000"` 等效，二选一）。 |
| `rfrpc.toml` | `[[services]].target` | `"127.0.0.1:8080"` | 内网应用地址（也可填局域网其他机器如 `"192.168.1.50:8080"`）。 |

---

## 配置文件选择

- 用 `-c <文件>` 指定配置；省略 `-c` 时自动在当前目录查找同名 `.toml`、`.yaml`、`.yml` 或 `.json` 文件。同一目录有多个候选文件时，请用 `-c` 明确选择。
- **TOML 顶层字段必须写在第一个 `[表头]` 之前**。证书、密钥、分片与静态目录的相对路径均以**主配置文件所在目录**为基准（日志文件相对进程工作目录）。
- 原生配置默认拒绝未知字段，修改后随时可用 `rfrps verify -c rfrps.toml` / `rfrpc verify -c rfrpc.toml` 离线检查。

| 公共顶层字段 | 默认值 | 说明 |
|---|---|---|
| `schema_version` | `1` | 配置格式版本号，固定填 `1`。 |
| `mode` | `"native"` | 默认为原生模式；直接加载官方 frp 配置请用命令行 `--mode frp`。 |
| `includes` | `[]` | 拆分的子配置文件列表（详见[分片配置与环境变量](#分片配置与环境变量)）。 |

## 网关

示例：[rfrps.toml](examples/rfrps.toml) · [mTLS 网关](examples/mtls/rfrps.toml)

| `rfrps.toml` 顶层字段 | 默认值 | 说明 |
|---|---|---|
| `listen` | `"0.0.0.0:7443"` | 客户端隧道连接地址（默认 TCP，[QUIC](#quic) 模式为 UDP）。 |
| `proxy_bind` | `"0.0.0.0"` | 映射业务端口绑定的本机 IP（填 `"127.0.0.1"` 可限制仅供网关本机反代访问）。 |
| `direct_ports` | 未设置 | 开启 [PTCP 或 VNET 直连](#可选的私有-tcp-直连)时填写两个不同的 UDP 探测端口，如 `[7444, 7445]`。 |
| `gateway_ca_file` | 未设置 | 验证网关自身证书的 CA 文件（客户端与网关使用不同 CA 时填写）。 |
| `auto_reload_tls` | `false` | 自动检测并热切换续期后的网关 TLS 证书文件（需配 `gateway_ca_file` 或 `tls.ca_file`）。 |
| `disconnect_on_device_expiry` | `false` | mTLS 模式下，设备证书过期时是否立即断开已建立的会话。 |
| `accept_backend_reports` | `false` | mTLS 设备授权下是否允许客户端上报 TCP/UDP 内网目标地址。 |
| `routes` / `port_limits` | `[]` | `[[routes]]` 配置[共享 HTTP/HTTPS/TCP 路由](#共享-http-和-https-端口)；`[[port_limits]]` 配置[端口限速](#带宽限制)。 |
| `private_services` / `grants` | `[]` | `[[private_services]]` 配置[私有服务访问白名单](#私有-tcp-和-udp)；`[[grants]]` 用于[独立设备授权](#设备授权)。 |
| `ssh` / `web` / `metrics` | 关闭 | 分别开启 [OpenSSH 反向转发](#ssh-反向转发)、[管理仪表盘](#管理页面与凭据)与 [Prometheus 指标](#prometheus-指标)。 |

## 客户端

示例：[rfrpc.toml](examples/rfrpc.toml) · [mTLS 客户端](examples/mtls/rfrpc.toml)

| `rfrpc.toml` 顶层字段 | 默认值 | 说明 |
|---|---|---|
| `server` | 必填 | 网关隧道地址，如 `"203.0.113.10:7443"` 或 `"[::1]:7443"`。 |
| `client_id` | 账户模式自动生成 | 仅用于 `[auth]` 模式，设置固定实例名可用 1–64 个 ASCII 字母、数字、`.`、`_` 或 `-`。登录账户由 `auth.name` 指定。独立 mTLS 或明文 SCRAM 必须省略 `client_id`，使用授权中的设备名。 |
| `server_name` | 取自 `server` | [自备网关证书](#自备网关证书)且连接 IP 与证书域名不一致时填写。 |
| `local_status` | `true` | 允许本机同用户执行 `rfrpc st`、`rfrpc info` 及 [`rfrpc drain/stop`](usage_zh.md#排空与停止客户端)。 |
| `local_reload` | `false` | 允许执行 [`rfrpc reload`](#重载) 热更新服务目标地址（依赖 `local_status = true`）。 |
| `dynamic_services` | `false` | 允许在线增删服务、换端口、改压缩策略与私有访问入口（依赖 `local_reload = true`）。 |
| `store_file` | 未设置 | 启用 [`rfrpc store` 动态映射持久化](#持久化动态映射)（如 `"routes.store"`，需开启 `dynamic_services`）。 |
| `dynamic_backends` / `dynamic_pool` | `false` | 分别允许热重载内置后端参数、客户端预热连接数。 |
| `dynamic_pool_limit` / `dynamic_ports` | `false` | 分别允许接受网关在线调整连接池上限、将未授权端口置为暂停而不拒绝整批注册。 |
| `reload_ca_on_reconnect` / `auto_renew_device` | `false` | mTLS 模式下重连时重读 CA 文件 / 自动接收续签后的设备证书。 |
| `services` / `access` | `[]` | `[[services]]` 定义对外或私有映射（最多 64 条）；`[[access]]` 定义私有服务访问端（最多 64 条）。 |
| `vnet.address` | 未设置 | [虚拟网络](#虚拟网络)本机 TUN 虚拟 IP 与前缀，如 `"10.223.189.2/24"`。 |

---

## 连接密钥与 TLS

**多数部署使用 Token 与自动 TLS 1.3 证书即可。** 两端配置 `[auth]` 并省略 `[tls]`。网关自动生成并续期证书，客户端凭 Connection Key 接入。

| 认证方案 | 适用场景 | 网关配置 | 客户端配置 |
|---|---|---|---|
| **Token + 自动证书（推荐）** | 单机或常规部署 | `[auth]`（或 `[auth.users.<名>]`）设密钥，省略 `[tls]` | `[auth]` 设同一密钥（具名账户加 `name`） |
| **Token + [自备证书](#自备网关证书)** | 校验固定网关域名证书 | `[auth]` + `[tls]`（`mode = "file"`） | `[auth]` + `[tls]`（`ca_file` 或 `use_system_ca`） |
| **[具名隧道账户](#隧道账户)** | 多客户端隔离密钥与端口 | `[auth.users.<名>]` 独立密钥与 `allow_ports` | `[auth]` 指定 `name = "<名>"` 及对应密钥 |
| **[OIDC](#原生-oidc-和外部凭据命令)** | 对接企业统一身份源 | `[auth.oidc]` + `[auth.users.<名>]` + `[tls]` | `[auth]`（`method = "oidc"`）+ `[tls]` |
| **[独立 mTLS 设备授权](#设备授权)** | 离线签发设备证书 | `[tls]` + `[[grants]]`（省略 `[auth]`） | `[tls]` 客户端证书与网关 CA |

常用 `[auth]` 字段（四选一指定密钥来源：`token_file` 推荐、`token_env`、`token` 内联、`token_command`）：

- `auth.token_file = "connection.key"` 指向单行 UTF-8 密钥文件。密钥至少 16 个字符，最多 512 字节。不能全为数字、由同一片段重复组成、含控制字符或在首尾留有空白。用 `openssl rand -base64 32 > connection.key` 生成，保留末尾的 `=`。建议文件权限为 `0600`，见 [Docker 挂载权限](docker_zh.md#挂载文件)。
- `auth.allow_ports = ["6000", "6010-6015"]`（仅网关）：允许客户端注册的公开端口范围（默认 `["1024-65535"]`，填 `[]` 则禁止所有公开端口）。

### 自备网关证书

需要用自有证书固定验证网关身份时，在两端追加 `[tls]`：

```toml
# rfrps.toml
[tls]
mode = "file"
cert_file = "gateway.crt"
key_file = "gateway.key"
```

```toml
# rfrpc.toml（若 server 填 IP，可在顶层加 server_name = "gateway.example.net"）
[tls]
mode = "file"
ca_file = "issuer.pem"      # 公共 CA 签发的证书可改用 use_system_ca = true
```

### 隧道账户

为每个账户分配独立密钥和端口范围。客户端填写 `auth.name` 选择具名账户，省略时请求全局登录。`client_id` 只标识实例。网关按全局和账户两份 `allow_ports` 的交集授权。

**只开放具名账户**时，在已有的 `[auth]` 下设置 `enabled = false`。这只关闭全局登录，仍保留全局端口上限。首次启动生成的是 `token`，仅删除 `token_file` 仍可能保留 `token`、`token_env` 或 `token_command`。新配置也可以只保留全局端口范围和具名账户，省略全局认证方法及凭据。

下面的示例使用两份独立生成的密钥。网关保存两份，office 和 home 各自只接收对应的一份。请替换原来的认证配置，避免重复定义 `[auth]`。

```sh
umask 077
openssl rand -base64 32 > office.token
openssl rand -base64 32 > home.token
```

```toml
# rfrps.toml
[auth]
enabled = false                 # Disable global login, keep named accounts
allow_ports = ["6000-6999"]

[auth.users.office]
token_file = "office.token"
allow_ports = ["6000-6099"]     # 实际可用端口为全局与该账户 allow_ports 的交集

[auth.users.home]
token_file = "home.token"
allow_ports = []                # 仅允许登录访问私有服务，不允许开放公网端口
```

```toml
# office 客户端的 rfrpc.toml
[auth]
name = "office"                 # 必填，指定要登录的网关账户名
method = "token"
token_file = "office.token"
```

运行 `rfrps usr office` 核对有效端口。新增、停用或轮换账户时，先预览，再把 `PREVIEW_ID` 替换成返回的 `data.previewId`。停用账户或更换凭据会断开该账户的旧会话。

```sh
rfrps reload users --dry-run -j
rfrps reload users --if-preview PREVIEW_ID
```

### Token 与 mTLS 混合示例

本机示例使用 [accounts 模板](examples/accounts/)。office 使用 mTLS，home 使用 Token。两者分别发布 6000 和 7000，均转到本机 8080。在仓库根目录执行，确保两个程序都在 `PATH` 中。

```sh
umask 077
mkdir -m 700 ../rfrp-accounts && cp docs/examples/accounts/*.toml ../rfrp-accounts/ && cd ../rfrp-accounts || exit 1
rfrps id init --server-name gateway.example.net --out issuer
rfrpc id req --name office --out device
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --user --name office --ca issuer --csr device/agent.csr --csr-sha256 "$digest" --ports 6000 --out issued

# Match the filenames in the three templates.
cp issuer/gateway.pem server.crt
cp issuer/gateway-key.pem server.key
cp issuer/ca.pem ca.crt
cp issued/agent.pem office.crt
cp device/agent-key.pem office.key
openssl rand -base64 32 > home.token
rfrps verify -c rfrps.toml
rfrpc verify -c office.toml
rfrpc verify -c home.toml
```

在该目录的三个终端分别运行 `rfrps -c rfrps.toml`、`rfrpc -c office.toml`、`rfrpc -c home.toml`。模板已定义 office 账户，无需再追加 `issued/grant.toml`。

分机部署时，在设备上生成私钥和 CSR，签发前通过可信渠道核对设备给出的 CSR SHA-256。`issuer/ca-key.pem` 只留在离线签发端。网关使用 `server.crt`、`server.key`、`ca.crt`、`office.crt` 和 `home.token`。office 只需 `ca.crt`、`office.crt` 和自己的 `office.key`，home 只需 `ca.crt` 和 `home.token`。

在线续签时保留原始 CSR 和签发的单账户授权文件，参见 `rfrps id renew-device --help`。客户端开启 `auto_renew_device = true`，指定可信的 `tls.ca_file` 并确保设备证书目录可写。网关部署续签后的账户配置后执行 `rfrps reload users`。

### 原生 OIDC 和外部凭据命令

对接企业 HTTPS OIDC 身份服务时（模板见 [`docs/examples/oidc/`](examples/oidc/)），两端均需开启 `tls.mode = "file"`：

- **网关 `rfrps.toml`**：配置 `[auth.oidc]`（`issuer`、`audience`、可选私有根 `ca_file`），并在 `[auth.users.<名>]` 下设 `method = "oidc"` 与 `subject = "<JWT sub>"`。
- **客户端 `rfrpc.toml`**：设 `auth.name` 与 `auth.method = "oidc"`，在 `[auth.oidc]` 中三选一提供签名 JWT 访问令牌（`typ` 为 `at+jwt`）：`token_file`、`token_endpoint` + `client_id` + `client_secret_file`，或 `token_command`。
- **外部凭据命令（`token_command`）**：无论用于 Token 还是 OIDC，写成绝对路径参数数组（如 `["/usr/local/bin/get-token", "arg"]`），且启动与 `verify` 时必须显式传入 `--allow-unsafe=TokenSourceExec`（嵌入式 SDK 禁用此功能）。

## 设备授权

从仓库根目录复制 [独立 mTLS 模板](examples/mtls/) 到新目录。该配置使用 `[tls]` 与 `[[grants]]`。两端都省略 `[auth]`，客户端还要省略 `client_id`。

```sh
umask 077
mkdir -m 700 ../rfrp-device && cp docs/examples/mtls/*.toml ../rfrp-device/ && cd ../rfrp-device || exit 1
rfrps id init --server-name edge.test --out issuer
rfrpc id req --name studio --out device
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --name studio --ca issuer --csr device/agent.csr --csr-sha256 "$digest" --ports 6000 --out issued
# Gateway files. Append the grant once to the fresh template.
cp issuer/gateway.pem issuer/gateway-key.pem issuer/ca.pem .
cat issued/grant.toml >> rfrps.toml
# Client files. Both peers use the same ca.pem in this local demo.
cp issued/agent.pem device/agent-key.pem .
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

分机部署时，网关保留 `gateway.pem`、`gateway-key.pem` 和 `ca.pem`，客户端保留 `agent.pem`、`agent-key.pem` 和 `ca.pem`。在设备上生成 CSR，通过可信渠道核对摘要后再签发。CA 私钥只留在离线签发端。运行 `rfrps reload grants --dry-run -j` 预览授权变更，通过 `--if-preview` 应用。续签见 `rfrps id renew-device --help`。

### 明文 SCRAM

仅在已有独立加密保护的专网使用。SCRAM 验证身份，业务流量仍为明文。下面的本机示例从一个新的私有目录开始。两端都移除 `[auth]` 和 `[tls]`，客户端省略 `client_id`。

```sh
umask 077
rfrps id scram --name studio --ports 6000 --out credentials
cp credentials/verifier.json .
cp credentials/password.txt .
cat > rfrps.toml <<'EOF'
listen = "127.0.0.1:7443"
proxy_bind = "127.0.0.1"
[transport]
protocol = "tcp"
encryption = "off"
EOF
cat credentials/grant.toml >> rfrps.toml
cat > rfrpc.toml <<'EOF'
server = "127.0.0.1:7443"
[transport]
protocol = "tcp"
encryption = "off"
[scram]
username = "studio"
password_file = "password.txt"
[[services]]
name = "web"
port = 6000
target = "127.0.0.1:8080"
EOF
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

只把 `grant.toml` 追加到网关 TOML。`verifier_file` 指向独立的 `verifier.json`，路径相对于网关配置目录。分机时 `password.txt` 只交给客户端。

---

## 端口映射

在 `rfrpc.toml` 中每增加一个 `[[services]]` 表即增加一条映射：

```toml
[[services]]
name = "web"
type = "tcp"                # 默认 "tcp"；可选 "udp", "http", "https", "tcpmux", "ptcp", "pudp", "vnet"
port = 6000                 # 网关端口（也可写 listen = ":6000"，二选一）
target = "127.0.0.1:8080"   # 客户端访问的内网目标地址
```

| 常用 `[[services]]` 字段 | 默认值 | 说明 |
|---|---|---|
| `name` | 必填 | 客户端内唯一名称，可用 `rfrpc st <name>` 查询。 |
| `type` | `"tcp"` | `"tcp"` / `"udp"` 独占网关端口；`"http"` / `"https"` / `"tcpmux"` 配合网关 `[[routes]]` 共享端口；`"ptcp"` / `"pudp"` / `"vnet"` 为私有访问。 |
| `port`（或 `listen`） | 必填（私有服务省略） | `1–65535`，或填 `0`（`":0"`）由网关自动分配空闲端口。同号 TCP 与 UDP 可并存。 |
| `target` | 必填（内置文件/代理/VNET 省略） | `主机:端口`、`http://主机:端口`、`https://主机:端口` 或 `unix:/路径`。 |
| `compression` | 继承客户端 `[transport]` | `"auto"`、`"on"` 或 `"off"`（见[压缩](#压缩)）。 |
| `multiplex` | 继承 `transport.multiplex` | 单条服务独立开关 [TCP 多路复用](#tcp-多路复用)。 |
| `bandwidth_limit` | 不限速 | 单服务双向总限速，如 `"2 MiB/s"`（见[带宽限制](#带宽限制)）。 |
| `proxy_protocol` | 关闭 | `"v1"` 或 `"v2"`（UDP 仅 `"v2"`），向后端发送真实访客 IP（见[传递来源地址](#向后端传递来源地址)）。 |
| `cert_file` / `key_file` / `ca_file` | 未设置 | 客户端侧终止访客 TLS，或校验 `https://` 后端的自定义根证书。 |

### 连续端口映射

用 `count` 一行映射一段连续的 TCP 或 UDP 端口（先在网关 `allow_ports` 放通 `"6000-6002"`）：

```toml
[[services]]
name = "worker"
type = "tcp"
port = 6000
count = 3                   # 自动展开为 6000->8000、6001->8001、6002->8002
target = "127.0.0.1:8000"
```

### 自动分配端口

把 `port = 0`（或 `listen = ":0"`）交给网关从 `allow_ports` 中自动挑选空闲端口，启动后运行 `rfrpc st` 或 `rfrps proxies` 查看实际分配的端口（Docker 环境请确保 `allow_ports` 落在容器 `-p` 已发布的端口范围内）：

```toml
[[services]]
name = "preview"
port = 0
target = "127.0.0.1:8080"
```

### UDP 端口映射

转发 UDP 只需设置 `type = "udp"`（隧道本身仍可保持默认 TCP `7443`，记得在网关防火墙和 Docker `-p 6000:6000/udp` 中开放业务 UDP 端口）：

```toml
[[services]]
name = "dns-or-game"
type = "udp"
port = 6000
target = "192.168.1.50:5000"
```

- 单包上限为 65,507 字节，来源关联空闲 30 秒后回收。v0.3.1 在系统提供目的地址信息时从收到请求的本机 IP 回包。若网关提示无法获取该信息，请将 `proxy_bind` 设为具体的本机 IP。
- 如需在高并发下限制 UDP 排队内存，可在 `rfrps.toml`（公网 UDP）或访问端 `rfrpc.toml`（PUDP）配置 `[transport.udp]`（`source_packets = 16`、`source_bytes = 131072`）及可选的 `[transport.udp.mapping]` / `[transport.udp.session]`（`max_sources`、`max_queued_packets`、`max_queued_bytes`），通过 `rfrps udp -j` 查看丢包统计。

---

## 共享 HTTP 和 HTTPS 端口

在网关用 `[[routes]]` 按域名和路径分流，在客户端注册匹配的 `http` 或 `https` 服务。下面使用 6000。若改用 80 或 443，默认授权范围 `1024–65535` 不包含这两个端口。请在全局及对应账户的 `allow_ports` 中显式放行所需端口，确认网关进程有权绑定并检查 `verify` 的警告。

```toml
# rfrps.toml（确保 allow_ports 包含 6000）
[[routes]]
type = "http"
port = 6000
host = "app.example.test"   # 支持精确域名或一级通配 *.example.test
path = "/"                  # 可选，默认 "/"，按最长路径段匹配
client = "studio"           # 具名账户请改用 user = "office"
service = "web"
```

```toml
# rfrpc.toml（顶层 client_id = "studio"）
[[services]]
name = "web"
type = "http"
port = 6000
target = "http://127.0.0.1:8080"
```

**HTTPS 三种终止方式任选：**

| 方式 | 网关 `[[routes]]` | 客户端 `[[services]]` |
|---|---|---|
| **网关解密 HTTPS**（支持按 `path` 分流、HTTP/2、`basic_auth`） | `type = "https"`，填 `cert_file` 与 `key_file` | `type = "https"`，`target = "http://127.0.0.1:8080"` |
| **SNI 透传给内网后端解密** | `type = "https"`，省略证书字段 | `type = "https"`，`target = "127.0.0.1:8443"`（无 `http://` 前缀） |
| **SNI 透传到客户端解密** | `type = "https"`，省略证书字段 | `type = "https"`，填 `cert_file` 与 `key_file`，`target = "http://127.0.0.1:8080"` |

### 在线更新共享路由

修改 `rfrps.toml` 中已有监听端口上的 `[[routes]]`（如增删域名、路径、副本权重或健康检查）后，可零停机热更新：

```sh
rfrps verify -c rfrps.toml
rfrps reload routes --dry-run -j
rfrps reload routes --if-preview PREVIEW_ID
```

### 在线更换站点证书

网关解密 HTTPS 或加密 TCPMUX 的站点证书续期后，覆盖原 PEM 文件路径并执行 `rfrps reload vhost`（或先 `--dry-run -j` 预览，再用 `--if-preview` 应用），可用 `rfrps cert` 查看当前加载的站点证书有效期。

## 共享 TCP 入口

通过 HTTP/1.1 `CONNECT` 让多个 TCP 服务（如多台 SSH 或数据库）共用一个网关端口（`type = "tcpmux"`）：

```toml
# rfrps.toml
[[routes]]
type = "tcpmux"
port = 6000
host = "app.example.test"
connect_port = 80
client = "studio"
service = "app"
```

```toml
# rfrpc.toml
[[services]]
name = "app"
type = "tcpmux"
port = 6000
target = "127.0.0.1:8080"
```

## 负载均衡与健康检查

多个客户端提供同一入口时，在网关 `[[routes]]` 中用 `replicas` 列出备选节点，并可配置自动健康探测摘除故障节点：

```toml
[[routes]]
type = "tcp"                # HTTP/HTTPS 路由同样支持 replicas 与 balance
port = 6000
client = "studio"
service = "web"
weight = 2
replicas = [{ client = "studio-2", service = "web", weight = 1 }]
balance = "least_conn"      # 可选: "round_robin" (HTTP 默认), "least_conn" (TCP 默认), "ip_hash"

# HTTP / 网关解密 HTTPS 还可在上面加 health_path = "/ready"（返回 2xx 视为健康）
[routes.health]
interval_secs = 5
timeout_ms = 3000
failures = 2
successes = 1
```

### 从客户端查看路由健康状态

在客户端执行 `rfrpc st -H`（或 `rfrpc st web -H -j`），即可直接向网关查询当前服务关联路由的健康状态（`healthy` / `unhealthy` / `pending` / `mixed` / `unchecked`）。

## 向后端传递来源地址

- HTTP 与网关解密的 HTTPS 会自动写入 `X-Forwarded-For`、`X-Forwarded-Host`、`X-Forwarded-Proto`。
- 原始 TCP、HTTPS 透传或 UDP 后端若已开启 **PROXY Protocol** 解析，可在客户端 `[[services]]` 中添加 `proxy_protocol = "v2"`（TCP/透传也支持 `"v1"`）。

## 带宽限制

支持在客户端按单条服务限速，或在网关按入口端口总流量限速（单位支持 `B/s`、`KiB/s`、`MiB/s`、`GiB/s`）：

```toml
# 客户端 rfrpc.toml 的 [[services]] 内：限制单服务上下行共享额度
bandwidth_limit = "2 MiB/s"

# 网关 rfrps.toml 末尾：限制该端口所有客户端合计额度
[[port_limits]]
port = 6000
bandwidth_limit = "8 MiB/s"
```

## 内置后端

客户端无需额外部署 Nginx 或代理软件，可在 `[[services]]` 下直接启用四种内置后端：

### HTTP 桥接

复用后端 HTTP 连接、改写 `Host` 或注入请求头（示例见 [`examples/split/rules/bridge.toml`](examples/split/rules/bridge.toml)）：

```toml
[[services]]
name = "web"
port = 6000
target = "http://127.0.0.1:8080"

[services.http]
host_header_rewrite = "app.example.net"
# enable_http2 = true       # 客户端终止 TLS 时默认开启
# backend_http2 = false     # 后端支持 h2/h2c 时可开启
# target_per_request = true # 热重载 target 后让长连接上的新请求立即切到新后端

[services.http.request_headers]
X-Forwarded-By = "rfrpc"
```

### 静态文件 / 正向代理 / Unix 套接字与 TLS 转明文

- **静态文件目录（`[services.files]`）**：省略 `target`，配置 `root = "public"`（可选 `strip_prefix = "docs"`、`list_directory = false`、Basic 认证 `user` + `password`）。
- **受控正向代理（`[services.forward]`）**：省略 `target`，配置 `protocol = "http"`（或 `"socks5"`）、必填 `user` + `password`、白名单 `allow_targets = ["127.0.0.1:8080"]` 及 `max_connections = 64`。
- **Unix 套接字与客户端 TLS 转明文**：`target = "unix:echo.sock"`（Linux 抽象套接字写 `"unix:@echo"`）；或在普通 TCP 服务上同时填 `cert_file` 与 `key_file`，由客户端解密访客 TLS 后将明文流转给 `target`。

---

## 私有 TCP 和 UDP

只允许指定设备访问内网服务、**不在网关开放任何公网业务端口**时，使用 `ptcp` 或 `pudp`（完整三端模板见 [`docs/examples/private/`](examples/private/)）：

1. **网关 `rfrps.toml`**：配置两个[具名账户](#隧道账户)（如 `studio` 与 `laptop`），并声明白名单：
   ```toml
   [[private_services]]
   provider = "studio"
   service = "web"
   type = "ptcp"            # 或 "pudp"
   allow = ["laptop"]
   ```
2. **提供端 `rfrpc.toml`（`studio`）**：`[[services]]` 设 `name = "web"`、`type = "ptcp"`、`target = "127.0.0.1:8080"`（无需 `port`）。
3. **访问端 `rfrpc.toml`（`laptop`）**：在访问者本机回环地址监听入口：
   ```toml
   [[access]]
   type = "ptcp"
   provider = "studio"
   service = "web"
   bind = "127.0.0.1:16000"
   ```
   启动三端后，在访问端直接请求 `http://127.0.0.1:16000/` 即可访问提供端的 `8080` 服务。

`[[access]]` 用 `provider`、`service` 和 `type` 指定服务。`name` 只写在提供端的 `[[services]]`。使用 [PUDP 示例](examples/private/access.toml)时，三端均选择 `pudp`，用 UDP 客户端访问对应的 UDP 后端。PUDP 只支持中转，省略 `direct` 和 `path`，或在访问端指定 `path = "relay"`。

### 重载网关私有规则

修改网关 `[[private_services]]` 授权名单后，执行 `rfrps reload private --dry-run -j` 预览，再用 `rfrps reload private --if-preview PREVIEW_ID` 即时生效（被撤权的连接会立即断开）。

### 重载私有访问入口

访问端开启 `local_reload = true` 与 `dynamic_services = true` 后，修改 `[[access]]` 可通过 `rfrpc reload -c access.toml` 在线增删本机监听入口。

### 可选的私有 TCP 直连

默认所有流量经网关安全中转。若希望 `ptcp`（或 `vnet`）优先尝试点对点直连、失败自动回退中转（无需自建 STUN）：

- 网关顶层加 `direct_ports = [7444, 7445]`（防火墙放通这两个 UDP 端口），并在对应 `[[private_services]]` 设 `direct = true`。
- 提供端对应 `[[services]]` 设 `direct = true`。
- 访问端 `[[access]]` 的 `path` 默认 `"auto"`（优先局域网/公网直连，失败走中转；也可强制 `"direct"` 或纯中转 `"relay"`），用 `rfrpc info -j` 查看 `access[].routing.last_path`。

## 虚拟网络

Linux 客户端（需 `/dev/net/tun` 与 `NET_ADMIN` 权限）可通过 `type = "vnet"` 建立点对点虚拟 IP 网卡（MTU `1420`，模板见 [`docs/examples/vnet/`](examples/vnet/)）：

- **网关**：`[[private_services]]` 设 `type = "vnet"`，`allow` 指定唯一对端账户。
- **提供端**：`[vnet]` 设 `address = "10.223.189.1/24"`，`[[services]]` 设 `type = "vnet"` 与 `peer = "10.223.189.2"`。
- **访问端**：`[vnet]` 设 `address = "10.223.189.2/24"`，`[[access]]` 设 `type = "vnet"`、`provider`、`service` 与 `peer = "10.223.189.1"`。

## SSH 反向转发

内网机器不想安装客户端时，网关可开启 `[ssh]`，直接让标准 OpenSSH 客户端通过公钥认证和 `ssh -R` 建立反向 TCP 隧道（禁止 Shell、命令执行与密码登录，模板见 [`docs/examples/ssh/`](examples/ssh/)）：

```sh
# 客户端无需安装 rfrpc，直接用系统 ssh 映射网关 6000 -> 内网 8080
ssh -NT -i ./studio -p 2222 -o ExitOnForwardFailure=yes -R 6000:127.0.0.1:8080 studio@203.0.113.10
```

首次连接时，用网关上 `rfrps ssh` 显示的主机指纹核对 OpenSSH 提示。v0.3.1 之后的源码版本中，`-R 0:127.0.0.1:8080` 会从 `ports` 中按顺序选择第一个可用且不低于 1024 的端口。低端口需明确指定并具备绑定权限。RSA 登录的签名显示为 `rsa-sha2`，不区分 SHA-256 和 SHA-512。

### SSH 共享入口与私有访问

在 `[ssh.users.services]` 中把名称绑定到虚拟编号（如 `site = 10080`，编号本身不对外开端口），即可让 `ssh -R 10080:127.0.0.1:8080` 接入网关的 `[[routes]]`（HTTP/HTTPS/TCPMUX 域名路由）或 `[[private_services]]`（`provider = "ssh:studio"`，纯中转模式）。

### SSH 配置项

| `[ssh]` 字段 | 说明 |
|---|---|
| `ssh.listen` | SSH 反向转发监听地址与端口（如 `"0.0.0.0:2222"`）。 |
| `ssh.host_key_file` | 无口令的网关 OpenSSH 主机私钥路径（可用 `ssh-keygen -t ed25519 -N '' -f gateway_ssh_key` 生成）。 |
| `ssh.users[].name` / `public_key_file` | SSH 用户名及对应的单条 OpenSSH 公钥文件路径。 |
| `ssh.users[].bind` / `ports` | 独占 TCP 映射允许绑定的 IP（默认 `"127.0.0.1"`，对外需与 `proxy_bind` 一致）与允许的端口列表。 |
| `ssh.users[].services` | 命名服务与 `-R` 虚拟编号映射表（供 `[[routes]]` 或 `[[private_services]]` 引用）。 |

---

## 传输

`[transport]` 控制客户端与网关之间的底层隧道行为（转发 UDP 业务无需改此项，见 [UDP 端口映射](#udp-端口映射)）：

| `[transport]` 字段 | 默认值 | 说明 |
|---|---|---|
| `protocol` | `"tcp"` | 两端使用相同协议，可选 `"tcp"`、[`"quic"`](#quic)、[`"websocket"` 或 `"wss"`](#websocket-与-wss)。 |
| `encryption` | `"required"` | 默认强制 TLS 1.3（仅 TCP + [明文 SCRAM](#明文-scram) 可设为 `"off"`）。 |
| `multiplex` | 客户端 `false` / 网关 `true` | 是否在单条连接上多路复用并发流（见 [TCP 多路复用](#tcp-多路复用)）。 |
| `pool_count` | 网关 `4` / 客户端 `"auto"` | 预热空闲工作连接数（见[工作连接](#工作连接)）。 |
| `compression` | `"auto"` | **仅客户端配置**：`"auto"`、`"on"` 或 `"off"`（见[压缩](#压缩)）。 |

### 工作连接

`transport.pool_count` 提前建好空闲隧道连接以降低首包延迟：网关填 `0–16` 限制单客户端上限（默认 `4`）；客户端默认 `"auto"` 按需伸缩，也可固定填 `0–16`。网关可用 `rfrps pool -d` 查看空闲池状态。

### 编解码容量

启动时通过 `--codec-capacity` 设置进程的并发压缩和解压任务上限。默认 `auto` 为实际工作线程数 × 8。手动值会限制在工作线程数 × 2 到 × 16 之间，超出范围时会提示实际采用的值。

### TCP 多路复用

高并发短连接场景可在 `rfrpc.toml` 的 `[transport]` 中开启 `multiplex = true`；大文件高吞吐场景可保持 `false`（独立连接）。v0.3.x 支持在单条 `[[services]]` 中单独覆盖 `multiplex = true / false` 实现混用。QUIC 与 OIDC 始终启用复用。

### WebSocket 与 WSS

需要穿透企业 HTTP 反向代理或四层网关时，在两端 `[transport]` 同步设置：

- 前置 HTTP 反代按路径转发 HTTP/1.1 Upgrade：设 `protocol = "websocket"` 与匹配的 `websocket_path = "/rfrp"`。
- 直连或四层 TLS 透传：设 `protocol = "wss"` 与匹配的 `websocket_path`。

### 出站代理

内网客户端必须经过正向代理（HTTP CONNECT / HTTPS / SOCKS5，支持 1–4 跳链式代理，不适用于 QUIC）才能访问公网网关时，在 **`rfrpc.toml`** 配置：

```toml
[transport]
dial_timeout_ms = 10000
# source_ip = "192.0.2.10"  # 可选：指定出站本机源 IP

[transport.proxy]
type = "https"              # "http", "https", 或 "socks5"（多跳请改成 [[transport.proxy]] 数组）
address = "proxy.example.com:8443"
user = "edge"               # 可选认证，需与单行密码文件 password_file 同时填写
password_file = "proxy.pass"
# ca_file = "proxy-ca.pem"  # 仅私有 CA 的 HTTPS 代理需要
```

#### 自定义 DNS 与环境代理

在客户端 `[transport]` 中可单独设置：

- `dns_server = "192.168.1.1"`：仅用于解析网关或第一跳代理域名。
- `proxy_from_env = true`：未配置显式 `[transport.proxy]` 时，自动读取进程环境变量 `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` 与 `NO_PROXY`。

### QUIC

在两端 `[transport]` 同时设置 `protocol = "quic"`，并在网关防火墙（及 Docker `-p 7443:7443/udp`）放通 **UDP** 隧道端口，重启两端后用 `rfrps ts -T quic` 确认。

移除两端显式的 `multiplex = false` 和 `encryption = "off"`。QUIC 要求 TLS 1.3 和复用。`--workers auto` 的适用条件见[工作线程](usage_zh.md#工作线程)。

### 压缩

**只在客户端 `rfrpc.toml` 设置**（网关无需配置）：可在 `[transport]` 设全局默认，也可在单条 `[[services]]` 单独覆盖：

- `"auto"`（默认）：自动采样评估，对难压缩数据自动跳过，兼顾带宽与 CPU。
- `"on"` 对符合条件的数据块尝试 Zstandard 压缩，适合日志和重复文本。
- `"off"`：关闭压缩（推荐用于已加密流量如 HTTPS/SSH、音视频压缩包，或高吞吐内网测速）。

`auto` 和 `on` 都跳过小于 1 KiB 的数据块。压缩至少节省 10% 时才发送压缩数据。编码资源忙时也可能发送原始数据。若同一数据流混有机密信息和外部可控输入，建议设为 `off`。

---

## 分片配置与环境变量

在主配置的第一个表头前设置 `includes`。文件放在主配置目录或其子目录中，可混用 TOML、YAML、JSON。[split 示例](examples/split/)按角色分别加载文件。

- **客户端** `includes = ["rules/site.toml"]`。可包含 `[[services]]`、`[[access]]`。试用 HTTP 桥接时将 `site.toml` 替换成 `bridge.toml`，避免注册同名服务。
- **网关** `includes = ["rules/http.toml"]`。可包含 `[[routes]]`、`[[private_services]]`、`[[port_limits]]`、`[[grants]]`。
- **引用环境变量**：在支持动态值的字段（如 `listen`、`proxy_bind`、`server`、`client_id`、`port`、`host`、`target`）写 `target = { env = "RFRP_BACKEND" }`；连接密钥请用专用的 `auth.token_env = "RFRP_KEY"`。

本机验证时，在 `docs/examples/split` 中执行以下命令。分机时使用同一个 `RFRP_KEY`，只在客户端配置 `RFRP_BACKEND`。

```sh
RFRP_KEY=$(openssl rand -base64 32) || exit 1
export RFRP_KEY
export RFRP_BACKEND="127.0.0.1:8080"
rfrps verify -c gateway.toml
rfrpc verify -c client.toml
```

## 持久化动态映射

1. 先授权新端口。基础网关只允许 `6000`。要新增 `6001`，将已有 `[auth]` 下的设置改成 `allow_ports = ["6000-6001"]`。具名账户若有自己的端口列表，也要包含这两个端口。校验后启动网关，或按[账户重载步骤](#隧道账户)应用。
2. 在 `rfrpc.toml` 首个表头前设置 `local_reload = true`、`dynamic_services = true` 和 `store_file = "routes.store"`，保持 `local_status` 开启。[基础客户端模板](examples/rfrpc.toml)已设置前两项，只需取消 `store_file` 的注释。确保存储目录对客户端可写。首次启用或变更路径后重启客户端。
3. 在客户端目录另开终端，使用未占用的名称和端口试跑。

```sh
rfrpc store add demo 6001:8080
rfrpc store ls
rfrpc store set demo 6001:8081
rfrpc store rm demo
```

复杂条目（如 HTTP 或 PTCP `access`）可写进单文件后用 `rfrpc store add -f item.toml` 导入。

Store 条目与配置文件中的映射分开管理。`set` 替换整条记录。多人维护时先运行 `rfrpc store ls -j` 查看当前修订号，写入时加 `--if-revision N`，以免覆盖他人的更新。

## 重载

所有在线重载命令均支持先用 `--dry-run -j` 安全预览变更并获取 `preview_id` / `previewId`，核对无误后再加 `--if-preview <ID>` 原子生效：

| 要在线更新的内容 | 执行命令 | 前提或说明 |
|---|---|---|
| 客户端服务目标、增删映射、访问入口 | `rfrpc reload -c rfrpc.toml` | 预先开启 `local_reload = true`（增删服务加 `dynamic_services = true`）。 |
| 网关账户密钥与 `allow_ports` | `rfrps reload users` | 更新 `[auth]` 与 `[auth.users.*]`。 |
| 网关共享 HTTP/HTTPS/TCP 路由 | `rfrps reload routes` | 更新已有监听端口上的 `[[routes]]`。 |
| 网关私有服务白名单 | `rfrps reload private` | 更新 `[[private_services]]`。 |
| 网关 mTLS / SCRAM 设备授权表 | `rfrps reload grants` | 更新 `[[grants]]`。 |
| 网关解密 HTTPS 站点证书 / 隧道证书 | `rfrps reload vhost` / `reload tls` | 在原文件路径覆盖新 PEM 后执行。 |
| 网关预热连接池上限 | `rfrps reload pool` | 在线客户端需开启 `dynamic_pool_limit = true`。 |

> 修改监听地址（`listen`、`proxy_bind`）、网关地址（`server`）、传输协议（`protocol`）、`[web]`、`[metrics]`、`[ssh]` 或 `[log]` 等启动级参数需重启对应进程。

## 管理页面与凭据

无配置首次启动 `rfrps` 会自动开启仪表盘；手写 `rfrps.toml` 时默认关闭，按需添加 `[web]` 后访问 [http://127.0.0.1:7500/](http://127.0.0.1:7500/)：

```toml
[web]
enabled = true
listen = "127.0.0.1:7500"   # 非回环监听还需要 cert_file、key_file 及登录凭据
user = "admin"
password = "REPLACE_WITH_A_UNIQUE_DASHBOARD_PASSWORD"
session_minutes = 720
# 可选只读观察员账号：[web.viewer] 下设置不同的 user 与 password
```

自动生成的 TOML 使用 `web.password_hash`。在网关配置目录运行 `rfrps admin reset -c rfrps.toml`。非交互重置会把新密码写入 `.rfrps-admin-reset`，请安全领取后删除该临时文件。手写 `web.password` 时直接修改受保护的配置文件。两种方式都需重启 `rfrps`。

## Prometheus 指标

在 `rfrps.toml` 中开启独立回环采集端口（无需开启仪表盘）：

```toml
[metrics]
enabled = true
listen = "127.0.0.1:9091"
```

访问 `http://127.0.0.1:9091/metrics` 即可采集 `rfrp_native_sessions`、`rfrp_native_mappings`、`rfrp_native_connections` 与 `rfrp_native_payload_bytes_total`（含实时活动连接字节），`/healthz` 提供存活检查。

## 日志

省略 `[log]` 时输出到标准终端；如需结构化落盘并按天轮转清理：

```toml
[log]
to = "logs/gateway.jsonl"   # 容器内请保持 "console"
level = "info"              # trace | debug | info | warn | error
format = "json"             # "json" 或 "text"
max_days = 7
```

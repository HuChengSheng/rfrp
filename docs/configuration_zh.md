# rfrp 原生模式配置参考

[中文首页](../README_zh.md) · [English](configuration.md) · [安装与命令行](usage_zh.md) · [Docker](docker_zh.md) · [frp 兼容模式](frp_zh.md)

在网关使用 **`rfrps.toml`**，在内网服务一侧使用 **`rfrpc.toml`**。客户端主动连接网关，网关监听已授权的业务端口。STCP、XTCP 及与官方 frp 对接请看 [frp 兼容配置](frp_zh.md)。

**版本说明**　以下示例适用于当前源码。网关和所有原生客户端请使用同一版本构建。v0.1.1 的原生模式仅支持 TCP，协议与当前版本不兼容，请同步升级原生通信各端。[frp 兼容模式](frp_zh.md)仍可单独使用。

[分片与变量](#分片配置与环境变量) · [网关](#网关) · [SSH](#ssh-反向转发) · [客户端](#客户端) · [Store](#持久化动态映射) · [端口映射](#端口映射) · [私有服务](#私有-tcp-和-udp) · [虚拟网络](#虚拟网络) · [共享入口](#共享-http-和-https-端口) · [负载均衡](#负载均衡与健康检查) · [TCPMUX](#共享-tcp-入口) · [限速](#带宽限制) · [内置后端](#内置后端) · [传输](#传输) · [认证](#连接密钥与-tls) · [隧道账户](#隧道账户) · [混合认证](#token-与-mtls-混合示例) · [OIDC](#原生-oidc-和外部凭据命令) · [设备授权](#设备授权) · [仪表盘](#管理页面与凭据) · [Prometheus](#prometheus-指标) · [日志](#日志) · [重载](#重载)

## 运行示例

自动生成配置请看[快速开始](../README_zh.md#快速开始)。想同时试用 TCP 和 UDP，可运行[自带后端的本机演示](examples/README_zh.md#运行本机演示)。手动配置 TCP 时，优先使用与程序同一份源码中的 [rfrps.toml](examples/rfrps.toml) 和 [rfrpc.toml](examples/rfrpc.toml)。这组示例仅供本机访问。以下命令从主分支下载两份文件到**新建的私有目录**。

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

在该目录分终端运行。若已有 8080 服务，可跳过第一个终端。使用示例后端时，转发请求应返回 `Hello through rfrp`。只提供 `public` 子目录的内容，避免暴露密钥。

```sh
# Terminal 1. Skip if you already have an app on 8080.
mkdir public
printf 'Hello through rfrp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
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

- `-c 文件` 或 `--config 文件` 指定已有配置。查询客户端状态时，`rfrpc -c client.toml st` 和 `rfrpc st -c client.toml` 等效。无参数时，程序在工作目录按自身名称查找 `.toml`、`.yaml`、`.yml` 或 `.json` 文件。发现多份配置需明确指定路径。空文件、不可读的文件或无效配置会阻止启动。请使用服务账户或 root 拥有的私有目录。
- 没有配置时，网关首次运行生成 `rfrps.toml`。客户端执行 `rfrpc -s HOST -m 6000:8080`，注册成功后生成 `rfrpc.toml`。快捷覆盖和保存使用 TOML。原生配置使用 UTF-8，最大 4 MiB，拒绝未知字段。
- 顶层字段必须放在第一个表头之前。表格中的 `auth.method` 指 `[auth]` 下的 `method`。每个 `[[services]]` 都开始一条新映射。凭据、证书和静态目录的相对路径从配置文件所在目录解析。日志路径从进程工作目录解析。

| 两端顶层字段 | 默认值 | 说明 |
|---|---|---|
| `schema_version` | `1` | 整数。当前原生配置仅支持版本 1。 |
| `mode` | `"native"` | `"frp"` 用于包含 `[compat]` 的[启动文件](frp_zh.md)。直接读取官方格式时用 `--mode frp`。 |
| `includes` | `[]` | 按顺序追加的分片文件名列表，放在首个表头之前。 |

## 分片配置与环境变量

将经常修改的映射和路由放入单独的文件。主文件先加载自身条目，再按 `includes` 的顺序追加分片并统一校验。名称或端口冲突按原有规则报错。主文件保管认证方式、传输、监听和重载开关。分片可以授予设备访问权限，请与主文件一样限制写入者。

| 角色 | 分片可以包含的列表 |
|---|---|
| `rfrpc` | `services`、`access` |
| `rfrps` | `routes`、`private_services`、`port_limits`、`grants` |

每份分片至少包含一条记录。支持混用 TOML、JSON 和 YAML。最多 64 个分片，含主文件合计不超过 4 MiB。只接受主配置目录内的相对文件名，禁止 `..`、重复文件及嵌套包含，不展开通配符。证书、凭据和静态目录等相对路径仍以**主配置所在目录**为基准。

```toml
# client.toml
includes = ["rules/site.toml"]
server = "127.0.0.1:7443"
client_id = "studio"
local_reload = true

[auth]
method = "token"
token_env = "RFRP_KEY"
```

```toml
# rules/site.toml
[[services]]
name = "site"
type = "http"
port = 18080
target = { env = "RFRP_BACKEND" }
```

复制[分片示例](examples/split/)，保留 `rules/` 目录。[网关](examples/split/gateway.toml)读取 [HTTP 路由](examples/split/rules/http.toml)，[客户端](examples/split/client.toml)读取[站点配置](examples/split/rules/site.toml)。先在本机 8080 端口启动 HTTP 服务，再在**同一终端**执行以下命令，让两个进程使用同一份临时密钥。

```sh
export RFRP_KEY="$(openssl rand -base64 32)"
export RFRP_BACKEND=127.0.0.1:8080
rfrps verify -c gateway.toml
rfrpc verify -c client.toml
rfrps -c gateway.toml &
gateway_pid=$!
rfrpc -c client.toml &
client_pid=$!
# Wait for registration, then check the route and the selected service.
curl -fsS --retry 6 --retry-connrefused --retry-delay 1 -H 'Host: site.example.test' http://127.0.0.1:18080/
rfrpc -c client.toml st -n site
# Stop only this demo before trying the next one.
kill "$client_pid" "$gateway_pid"
wait "$client_pid" "$gateway_pid"
unset RFRP_KEY RFRP_BACKEND
```

`{ env = "变量名" }` 读取单个完整值，字符串中的 `${NAME}` 会原样保留。变量名用英文字母、数字和下划线，不能以数字开头，最多 128 字节。值须为非空、无控制字符的 UTF-8 文本，最长 4096 字节。端口变量写十进制数字。变量缺失或类型错误时校验失败。

| 配置位置 | 可引用环境变量的字段 |
|---|---|
| 网关顶层 | `listen`、`proxy_bind` |
| 网关 `routes` / `port_limits` | 路由的 `port`、`host`、`client`、`service`，限速规则的 `port` |
| 客户端顶层 | `server`、`client_id` |
| 客户端 `transport` | `dns_server` |
| 客户端 `services` | `name`、`port`（含 `listen` 别名）、`target` |
| 网关 `private_services` 和客户端 `access` | `provider`、`service` |

连接密钥请使用专用的 `auth.token_env` 或 `auth.token_file`。普通字段可能出现在状态或日志里，切勿引用密钥。运行中的进程使用自己的环境，修改终端或容器的环境变量后需要重启。不要把变量值写进仓库。

分片修改沿用[重载规则](#重载)。客户端可用 `rfrpc reload -c client.toml --dry-run` 预览，网关设备授权可用 `rfrps reload grants --dry-run`。配置错误时保留旧状态，在与服务相同的环境中执行 `verify -c 主文件` 获取详情。TOML、JSON 和 YAML 都会定位分片及分片内的字段，能确定位置时同时显示行、列。可在已监听端口上[在线更新共享路由](#在线更新共享路由)。客户端可[重载私有访问入口](#重载私有访问入口)。

客户端重载报错时，`includes[0]` 表示第一个分片。例如 `includes[0] at line 11, column 6 [services[1].port]` 指向该分片第二条服务的入口端口。通过 `count` 展开的服务会定位到原始声明。`Store services[0].port` 指 Store 中第一条服务的端口，可用 `rfrpc store ls` 核对它与文件映射是否冲突。字段缺失时，可能显示其所在表的位置。

[备份配置](usage_zh.md#linux-离线备份)时，请一并保存主文件、全部分片与所需凭据，保留相对路径结构。在新主机上还需恢复目录外的文件和环境变量。

## 网关

[rfrps.toml](examples/rfrps.toml) · [设备证书示例](examples/mtls/rfrps.toml)

| 顶层字段 | 默认值 | 示例与作用 |
|---|---|---|
| `listen` | `"0.0.0.0:7443"` | 控制与工作连接共用的监听地址。填写本机 IP 和端口，例如 `"[::]:7443"`。默认监听 TCP，使用 QUIC 时监听 UDP。 |
| `direct_ports` | 未设置 | 网关监听 IP 上的两个不同 UDP 观测端口，例如 `[7444, 7445]`。PTCP 或 VNET 直连时需要。 |
| `proxy_bind` | `"0.0.0.0"` | 只填 IP。`"127.0.0.1"` 让所有映射仅供本机程序访问，例如本机反向代理。 |
| `gateway_ca_file` | 未设置 | 用于验证网关自身证书的签发 CA 文件。客户端和网关使用不同 CA 时填写。 |
| `auto_reload_tls` | `false` | 自动检查网关证书文件。配置 `gateway_ca_file` 或 `tls.ca_file` 用于验证。仅在名称、信任根和签发 CA 集合不变且到期时间更晚时自动切换。 |
| `disconnect_on_device_expiry` | `false` | 仅双向 TLS。设为 `true` 时设备证书到期会断开已有会话。新握手始终校验证书有效期。 |
| `accept_backend_reports` | `false` | 双向 TLS 设备授权可接收 TCP 和 UDP 服务的内网目标上报。仅在运维人员需要时开启。 |
| `grants` | `[]` | 适用于独立 mTLS 或明文 SCRAM 的授权表。填写 `[auth]` 时省略。 |
| `routes` | `[]` | 共享 TCP、HTTP、HTTPS 或 TCPMUX 入口。每个 `[[routes]]` 指定一个访问目标对应的服务。 |
| `port_limits` | `[]` | 按网关入口端口限制双向流量，每个端口最多一条规则。 |
| `private_services` | `[]` | 按提供端、服务名和私有协议配置设备访问名单。可[重载网关私有规则](#重载网关私有规则)。 |
| `ssh` | 关闭 | 为 OpenSSH 客户端开放独立的公钥认证反向 TCP 转发入口。 |
| `metrics` | 关闭 | 在独立回环地址提供 [Prometheus 指标](#prometheus-指标)。 |

## SSH 反向转发

当前源码支持标准 OpenSSH 反向 TCP 转发，内网主机无需安装 `rfrpc`。省略 `[ssh]` 即不开启 SSH 监听。SSH 连接使用自身的加密和公钥认证，原有 `rfrpc` 会话仍沿用自身的 TLS 和认证设置。禁止 Shell、远程执行、SFTP、本地正向转发和密码登录。

### 本机示例

将 [gateway.toml](examples/ssh/gateway.toml) 复制到新建的私有目录，在 `127.0.0.1:8080` 准备一个测试服务。生成本机测试用密钥并启动网关。

```sh
umask 077
set -C
openssl rand -base64 32 > connection.key
ssh-keygen -t ed25519 -N '' -f gateway_ssh_key
ssh-keygen -t ed25519 -N '' -f studio
rfrps verify -c gateway.toml
rfrps -c gateway.toml
```

在另一个终端进入同一目录，用网关公钥固定主机身份，执行以下命令并保持运行。

```sh
printf '[127.0.0.1]:2222 %s\n' "$(cat gateway_ssh_key.pub)" > known_hosts
ssh -NT -i ./studio -p 2222 -o IdentitiesOnly=yes \
  -o UserKnownHostsFile=./known_hosts -o StrictHostKeyChecking=yes \
  -o ExitOnForwardFailure=yes -R 6000:127.0.0.1:8080 studio@127.0.0.1
```

现在可以在网关访问 `127.0.0.1:6000`。如果后端是 HTTP 服务，可用 `curl http://127.0.0.1:6000/` 验证。SSH 客户端会连接自己所在主机的 8080 端口。可重复指定 `-R` 创建多条映射。使用 `-R 0:127.0.0.1:8080` 可申请授权列表中首个空闲端口，SSH 客户端会显示分配结果。关闭 SSH 会话会释放所属监听和连接。单独撤销一条映射时停止接受新连接，已有连接可以继续完成。

### SSH 共享入口与私有访问

同一条 OpenSSH 连接可以承载多个服务。网关在 `[ssh.users.services]` 中把服务名分配给 `-R` 编号，再用 `[[routes]]` 或 `[[private_services]]` 决定谁能访问。**编号本身不会开放端口**。例如 `site = 10080` 配合 `-R 10080:127.0.0.1:8080`，访问者应连接网关的 18080，网关按域名选中 `site`，由 SSH 客户端连接本机的 8080。

停止上面的示例，保留密钥和 `known_hosts`。把 [routes.toml](examples/ssh/routes.toml) 和 [access.toml](examples/ssh/access.toml) 放进同一目录。为获准访问私有服务的 `laptop` 生成独立账户密钥，然后启动网关。

```sh
umask 077
set -C
openssl rand -base64 32 > laptop.key
rfrps verify -c routes.toml
rfrpc verify -c access.toml
rfrps -c routes.toml
```

在另一个终端进入同一目录，按需要保留对应的 `-R` 参数，确保客户端本地有对应服务。

```sh
ssh -NT -i ./studio -p 2222 -o IdentitiesOnly=yes \
  -o UserKnownHostsFile=./known_hosts -o StrictHostKeyChecking=yes \
  -o ExitOnForwardFailure=yes \
  -R 10080:127.0.0.1:8080 -R 10443:127.0.0.1:8443 \
  -R 10022:127.0.0.1:22 -R 10600:127.0.0.1:9000 studio@127.0.0.1
```

| 入口 | 网关的匹配条件 | SSH 客户端本地目标 |
|---|---|---|
| HTTP | 18080，Host 为 `site.example.test` | 8080 |
| HTTPS 透传 | 18443，SNI 为 `secure.example.test` | 8443，后端提供证书 |
| TCPMUX | 18081，`CONNECT shell.example.test:22` | 22 |
| 私有 TCP | 仅允许 `laptop` 访问 `ssh:studio` 的 `private`，无公网业务端口 | 9000 |

用 `curl -fsS -H 'Host: site.example.test' http://127.0.0.1:18080/` 检查公开路由。测试私有访问时保留 `-R 10600:127.0.0.1:9000`，在 SSH 客户端的 TCP 9000 端口运行服务，在 laptop 上执行 `rfrpc -c access.toml`。如果转发 HTTP，在 laptop 上执行 `curl -fsS http://127.0.0.1:16000/`。分机部署请调整地址，只向网关和 laptop 分发 `laptop.key`。提供端仅需自己的 SSH 私钥和已核实的网关主机公钥。

私有访问端通过 TLS 1.3 连接网关，网关通过已有 SSH 通道转发。标准 OpenSSH 不参与 rfrp 的局域网探测、打洞或 QUIC 对端认证，所以 `path = "auto"` 直接中转，`rfrpc info` 记录 `ssh_relay_only`。`"relay"` 显式指定中转。`"direct"` 禁止中转，因此配置检查会拒绝该组合。需要直连时，请在提供端运行 `rfrpc`，按[私有 TCP 直连](#可选的私有-tcp-直连)配置两端和网关。两段加密都在网关终止，需要端到端保密时请使用应用层加密。

### SSH 配置项

| 字段 | 说明 |
|---|---|
| `ssh.listen` | 必填，SSH 登录入口的 IP 和 TCP 端口。与转发的业务端口和其他网关监听分开。 |
| `ssh.host_key_file` | 持久化的无口令 OpenSSH 主机私钥。仅授权网关账户读取。相对路径从配置文件所在目录计算。 |
| `ssh.users[].name` | 唯一的 SSH 登录名，1–64 个 ASCII 字母、数字、点、连字符或下划线。可配置 1–256 条 `[[ssh.users]]`。 |
| `ssh.users[].public_key_file` | 每个用户一份独立的 OpenSSH 公钥文件，只放一条普通公钥。注释不决定身份。拒绝附加选项、重复公钥和复用主机公钥。 |
| `ssh.users[].bind` | 独占 TCP 端口的网关监听地址，默认 `127.0.0.1`。只允许回环地址或与 `proxy_bind` 完全相同的 IP，客户端请求必须匹配。 |
| `ssh.users[].ports` | 可选。独占 TCP 端口，离线时仍保留，独立于 `auth.allow_ports`。`-R 0` 只从该列表分配。网关 `[[port_limits]]` 按实际入口端口生效。 |
| `ssh.users[].services` | 可选。服务名对应 1–65535 的 `-R` 编号。同一用户的编号与独占端口不得重复，合计 1–64 个。请求使用默认的回环绑定。共享入口监听 `proxy_bind`，同一个命名服务只能关联同一协议、同一入口端口。 |

分机部署时各端在本机生成并保留私钥。只将客户端公钥交给网关，并将通过可信渠道核对过的网关公钥交给客户端。将 `ssh.listen` 改为客户端可达的网关地址，同步替换 SSH 目标和 known_hosts 中的主机地址。如果要让业务端口对全部 IPv4 接口开放，须同时设置 `proxy_bind` 和用户的 `bind` 为 `"0.0.0.0"`，并请求 `-R 0.0.0.0:6000:127.0.0.1:8080`。请通过防火墙限制访问范围。SSH 只保护 SSH 连接所在的一段。网关控制监听地址和端口，目标服务由 SSH 客户端选择。

修改 SSH 配置或密钥文件后重启 `rfrps`。用 `rfrps ssh` 核对运行中的主机指纹，和 `ssh-keygen -lf gateway_ssh_key.pub` 的输出比较。使用 `rfrps ts -T ssh`、`rfrps proxy -u studio`、`rfrps conn -p 6000`、`rfrps ev -T ssh` 查询会话、映射、活动连接和事件。控制台支持按传输协议和用户筛选，密钥指纹仅供本地管理查询。上游 SSH 专用命令语法请使用 [frp 模式](upstream/frp-v0.72.0.md#ssh-tunnel-gateway)。

## 客户端

[rfrpc.toml](examples/rfrpc.toml) · [设备证书示例](examples/mtls/rfrpc.toml)

| 顶层字段 | 默认值 | 示例与作用 |
|---|---|---|
| `server` | 必填 | 网关地址，例如 `"edge.example.net:7443"` 或 `"[::1]:7443"`。只有 `-s` 快捷参数会补全省略的端口。 |
| `client_id` | 实例标识 | 快捷启动会生成并保存。手写账户配置省略时，每次启动独立生成随机标识，重连与重载时保留。需要固定实例名称时，指定 1–64 个 ASCII 字母、数字、点、下划线或连字符。此字段不决定身份或权限。独立设备授权模式省略。 |
| `server_name` | `server` 的主机部分 | 文件证书或双向 TLS 模式下用于校验证书的 DNS 名称或 IP。自动证书使用内置名称。明文模式省略。 |
| `local_status` | `true` | 允许同一运行用户在本机查询状态和实例信息，以及[排空与停止客户端](usage_zh.md#排空与停止客户端)。 |
| `local_reload` | `false` | 依赖 `local_status`。允许本机重载目标地址。快捷方式保存新配置时启用。 |
| `dynamic_services` | `false` | 依赖 `local_reload`。允许增删服务、换端口、修改服务压缩策略和更新 PTCP/PUDP 访问入口。快捷方式保存新配置时启用。 |
| `store_file` | 未设置 | 启用[动态映射持久化](#持久化动态映射)，需开启 `dynamic_services`。路径相对于主配置。 |
| `dynamic_backends` | `false` | 依赖 `local_reload`。允许更新后端类型、凭据和参数。新增服务同时开启 `dynamic_services`。也可用 `dynamic_plugins`，两者选一。 |
| `dynamic_pool` | `false` | 依赖 `local_reload`。允许客户端重载预热连接请求数。 |
| `dynamic_pool_limit` | `false` | 接受网关在线调整连接池上限。仍在接收新请求的客户端都需要开启。 |
| `dynamic_ports` | `false` | 开启后未授权端口进入暂停状态。默认未授权的固定端口会使整批注册失败。恢复设备授权可重新启用对应端口。自动分配使用 `services.port = 0`。 |
| `reload_ca_on_reconnect` | `false` | 仅双向 TLS。重新登录前重读 CA 文件，读取失败则稍后重试。 |
| `auto_renew_device` | `false` | 仅适用于独立或具名 mTLS 账户。用 `tls.ca_file` 指定可信的签发 CA，确保证书所在目录可写。安装经验证的新设备证书后客户端会重连。 |
| `services` | `[]` | 每个会话最多 64 条映射。空列表不开放业务端口。 |
| `access` | `[]` | 在本机回环地址访问授权的 PTCP 或 PUDP 服务，或连接虚拟网络对端。 |
| `vnet.address` | 未设置 | 本机虚拟地址及前缀。仅 VNET 使用。 |

客户端将主文件、分片与 Store 中的配置合并为一条登录消息。最多允许 64 条服务和 64 条访问入口。单条原生控制消息的 JSON 正文上限为 **64 KiB**，不含 4 字节长度前缀。若 `rfrpc verify -c rfrpc.toml` 提示消息超限，请同步缩短两端引用的服务名或提供端标识，或按不同身份拆分到多个客户端。只拆分配置文件无法减少登录消息大小。

## 持久化动态映射

使用当前源码构建的原生客户端。在 `rfrpc.toml` 顶层启用下列设置，首次启用或更改文件路径后重启客户端。`0.1.1` 镜像不支持原生 Store。

```toml
local_reload = true
dynamic_services = true
# Relative to the main configuration file. The directory must already exist.
store_file = "routes.store"
```

配置文件位于 `/etc/rfrp/rfrpc.toml` 时，映射写入 `/etc/rfrp/routes.store`。请将整个目录[以读写方式挂载](docker_zh.md#保存动态映射)。每个客户端独占一个 Store。使用 `--config-dir` 启动多个实例时，把 Store 和锁文件放在扫描目录之外。

在运行客户端的主机上以相同用户执行。示例从空 Store 开始，需先在网关授权 6001 端口。省略 `-c` 时从当前目录查找配置。

```sh
rfrpc help store
rfrpc store ls -j
rfrpc store add demo 6001:8080 --dry-run
rfrpc store add demo 6001:8080 --if-revision 0
rfrpc store get demo -j
rfrpc store set demo 6001:8081 --if-revision 1
rfrpc st demo
rfrpc store rm demo --if-revision 2
rfrpc store add dns 6001:192.168.1.50:53/udp
```

- `add` 要求新名称，`set` 完整替换已有条目，`rm` 删除条目。只改目标时已有连接继续使用原目标，移动端口或删除映射会关闭相关连接。切换服务协议请先删除旧条目。使用 `0:8080` 请求网关自动分配端口，重启后端口可能变化。
- `ls -j` 中的 `revision` 是持久版本，首次写入前为 0。内容变化后加 1。`--if-revision` 可选，版本不符时拒绝覆盖。`--dry-run` 只做本地校验，实际应用时才检查网关授权、绑定端口和写入权限。用 `rfrpc info -j` 查看 `store_revision`、`store_entries` 及每条映射的 `source`。
- Store 不覆盖主配置和分片。若文件有待生效的映射变化，请先用 `rfrpc reload` 单独应用。文件与 Store 合计最多 64 条服务和 64 条私有访问入口。保持 JSON 快照由客户端独占写入，备份时另存该文件。运行中若检测到外部修改，后续写入会被拒绝，检查文件后重启。
- 首次成功写入会创建 Store 文件。旁边的 `.lock` 是写入锁。只有读权限时，客户端会警告并继续使用能读取的有效映射。已有文件损坏或不可读时启动失败。若网关接受了新映射但最后的文件替换失败，客户端将断开并用旧映射重新连接。遇到超时先查询状态再重试。

用 `-f` 传入一条完整定义，例如将以下内容保存为 `web.toml`，执行 `rfrpc store add -f web.toml`。网关应先配置匹配域名、设备、服务名和端口的共享路由。

```toml
kind = "service"
name = "docs"
type = "http"
port = 8088
target = "http://127.0.0.1:8080"
```

`kind = "service"` 支持 TCP、UDP、HTTP、HTTPS、TCPMUX、PTCP 和 PUDP。目标可用 `host:port`，HTTP 和网关解密的 HTTPS 也可写 `http://host:port`。省略 `compression` 时继承[客户端默认值](#压缩)。私有服务省略 `port`，PTCP 提供端可设置 `direct = true`。证书、内置后端、VNET 和认证设置留在主配置。下面是私有访问端的单条定义，需要预先配置[设备身份和私有服务授权](#私有-tcp-和-udp)。

```toml
kind = "access"
name = "office-web"
type = "ptcp"
provider = "studio"
service = "web"
bind = "127.0.0.1:16000"
# PTCP supports auto, direct and relay. Omit path for PUDP.
path = "auto"
```

## 端口映射

在 `rfrpc.toml` 中重复使用 `[[services]]`。表中的两种端口写法每条服务只选一种。

| 字段 | 默认值 | 说明 |
|---|---|---|
| `services.name` | 必填 | 会话内唯一，1–128 个 UTF-8 字节，不含控制字符。可用 `rfrpc status web` 按名称查看。 |
| `services.type` | `"tcp"` | `"tcp"` 和 `"udp"` 默认独占对应协议端口。`"http"`、`"tcpmux"` 和 `"https"` 使用网关的共享入口。 `"ptcp"`、`"pudp"` 和 `"vnet"` 仅供授权设备访问。 |
| `services.listen` | 公开映射与 `port` 二选一 | `":6000"` 申请网关的 6000 端口。监听 IP 由 `proxy_bind` 决定。 |
| `services.port` | 与 `listen` 同义 | 指定 1–65535 中已授权的端口，独占 TCP 或 UDP 入口也可填 `0` 自动申请。TCP 和 UDP 可以使用同一个端口号。私有服务省略这两个字段。 |
| `services.count` | 省略 | [连续端口映射](#连续端口映射)。仅独占 TCP/UDP，每个会话展开后合计最多 64 条。 |
| `services.target` | VNET、静态文件和正向代理省略 | 可达的 `主机:端口`、`http://主机:端口`、`https://主机:端口` 或 `unix:/路径`。IPv6 使用方括号。HTTP 地址不带用户、路径和查询参数。UDP 只接受 `主机:端口`。 |
| `services.cert_file`、`services.key_file` | 无 | 由客户端解密访问者 TLS 时同时提供 PEM 证书链和私钥。 |
| `services.ca_file` | 系统信任根 | 仅用于验证 `https://` 后端的自定义 PEM 根证书。 |
| `services.compression` | 继承 | `"auto"`、`"on"` 或 `"off"`。显式填写会覆盖客户端默认值。 |
| `services.bandwidth_limit` | 不限速 | 该服务所有连接的双向共享额度，如 `"2 MiB/s"`。 |
| `services.proxy_protocol` | 关闭 | 向支持 [PROXY 协议](#向后端传递来源地址)的后端传递来源地址。 |
| `services.report_backend` | `false` | 仅直接 TCP 或 UDP 目标，要求双向 TLS 设备授权及网关开启 `accept_backend_reports`。可能暴露内网地址。 |
| `services.direct` | `false` | 允许[私有 TCP](#可选的私有-tcp-直连) 或[虚拟网络](#虚拟网络)直连，网关规则也必须允许。 |
| `services.peer` | 仅 VNET | 必填，对端的虚拟 IP，不含子网前缀。对端客户端必须使用该地址。 |
| `services.http`、`services.files`、`services.forward` | 无 | 可选 HTTP 设置、静态文件或正向代理，三选一。原有 `[services.plugin]` 写法仍可单独使用。 |

### 连续端口映射

```toml
[[services]]
name = "worker"
type = "tcp"
port = 6000
target = "127.0.0.1:8000"
# Pair gateway ports 6000–6002 with backend ports 8000–8002.
count = 3
```

网关须允许 6000–6002。客户端将规则展开成 `worker-6000`、`worker-6001`、`worker-6002`，分别连接本机 8000、8001、8002。也可使用 `type = "udp"`。设置 `count` 时必须指定固定非零入口端口和普通 `主机:端口` 目标。两端的末端端口都不能超过 65535。名称包含后缀最多 128 字节，限速对每条映射分别生效。显式 `count = 1` 保留端口后缀，省略该项保留原始名称。重载增减数量需要 `dynamic_services = true`。

### 自动分配端口

两端均需使用当前源码构建。使用 Token 时，在 `rfrps.toml` 已有的 `[auth]` 表中限制分配范围，例如 `allow_ports = ["6000-6010"]`，修改后用 `rfrps reload users` 生效。使用独立 mTLS 授权或 SCRAM 时，网关从设备获准使用的端口中选择。使用 Docker 时，按所需协议发布相同范围的端口，例如 `-p 6000-6010:6000-6010/tcp -p 6000-6010:6000-6010/udp`，另行检查宿主机防火墙规则。

```toml
# Append to rfrpc.toml. Only the public port is assigned at registration.
[[services]]
name = "preview"
port = 0
target = "127.0.0.1:8080"

[[services]]
name = "discovery"
type = "udp"
listen = ":0" # Equivalent to port = 0. Do not set both.
target = "127.0.0.1:5353"
```

在 `rfrpc st`、`rfrps proxies` 或管理页的端口映射列表中查看实际端口。对自动申请的服务，`rfrpc info -j` 中的 `requested_port` 为 0，`port` 为实际端口号，离线时为 null。TCP 和 UDP 分别申请，要求稳定地址或使用网关共享路由时请指定固定端口。

网关跳过控制、管理和共享路由端口，同一批中的固定端口优先。每个自动申请的服务最多尝试绑定 256 次。分配失败会拒绝整批注册，重载失败时原有映射继续运行。预览不占用端口。

网关在内存保留最近 1,024 条分配记录，按客户端身份、协议和服务名查找。重连时优先尝试仍获授权且空闲的原端口。历史记录不占用端口，网关重启后清空。开启 `dynamic_ports = true` 后，撤销已分配端口的授权会关闭活动连接并暂停映射，恢复授权后可重新启用。重载时调整服务顺序会保留暂停状态。重新登录时按最新授权申请端口。

### UDP 端口映射

隧道默认通过 TCP 7443 建立，也可以使用 [QUIC](#quic)。原生模式按来源地址和端口区分访问者，保留数据报边界，包括空包。网关空闲 30 秒后回收来源会话。单包上限 65,507 字节，每条映射最多 128 个来源，同时受会话的 128 条工作连接上限约束。拥塞时有界队列会丢包。

```toml
# Add to rfrpc.toml. Allow port 6000 on the gateway and publish 6000/udp in Docker.
[[services]]
name = "udp-demo"
type = "udp"
port = 6000
target = "192.168.1.50:5000"
```

#### 限制 UDP 队列

使用当前源码构建。公网 UDP 在 `rfrps.toml` 配置，私有 PUDP 在访问端的 `rfrpc.toml` 配置。限制只作用于本地入口收到的请求。各端独立配置，改动后重启对应进程。

```toml
# Per source address and port. These two values are the defaults.
[transport.udp]
source_packets = 16
source_bytes = 131072

# Optional ceilings for each mapping. Adjust to the application.
[transport.udp.mapping]
max_sources = 32
max_queued_packets = 256
max_queued_bytes = 1048576

# Optional shared budget for all UDP listeners on one client session.
[transport.udp.session]
max_sources = 96
max_queued_packets = 512
max_queued_bytes = 4194304
```

每个来源的 `source_packets` 范围为 1–1024，`source_bytes` 为 1–16777216 字节。映射层和会话层的可选上限为 `max_sources` 1–128、`max_queued_packets` 1–131072、`max_queued_bytes` 1–1073741824 字节。省略时保留已有来源队列和并发上限。额度按实际使用量扣减，不预分配配置的全部内存。

达到任一上限时丢弃整个新数据报。空包占用一个包名额。首包被拒绝时不会建立后端连接。出队或取消时释放队列额度，来源会话结束时归还来源名额。用 `rfrps udp -j` 查看 `udp.dropped_packets`，启用映射或会话额度后还可查看 `udp.mapping`、`udp.session` 和 `udp.drops`。

#### 按来源查看 UDP 后端

仅限双向 TLS 设备授权。网关顶层设 `accept_backend_reports = true`，在客户端相应 `[[services]]` 中设 `report_backend = true`，默认均关闭。仅在允许网关运维人员查看内网地址时启用。`rfrps conn -t udp -b` 显示每个来源关联的目标，`rfrps proxy -t udp -b` 显示该映射最近的报告。`connected` 只表示本地 UDP 套接字已经选定目标，不能证明数据送达。重载目标时，旧来源沿用原套接字，新来源使用新目标。

## 私有 TCP 和 UDP

`ptcp` 是 Private TCP，`pudp` 是 Private UDP。本节示例中两个 `rfrpc` 主动连接 `rfrps`。仅有 OpenSSH 的 TCP 提供端请参阅 [SSH 共享入口与私有访问](#ssh-共享入口与私有访问)。网关不开放业务端口。应用访问本机回环地址，网关按设备身份、服务名和协议授权，再中转到提供端。两段隧道各自默认使用 TLS 1.3，网关是受信任的中转方。需要连网关也无法读取内容时，请在应用层使用 HTTPS 或 SSH 等加密协议。

| 角色 | 示例文件 | 配置要点 |
|---|---|---|
| 网关 | [gateway.toml](examples/private/gateway.toml) | 每条 `[[private_services]]` 指定 `provider`、`service`、`type` 和允许访问的账户或设备授权名列表 `allow`。`allow_ports = []` 禁止公开端口。 |
| 提供端 studio | [provider.toml](examples/private/provider.toml) | `[[services]]` 使用 `type = "ptcp"` 或 `"pudp"`，填写 `name` 和 `target`，省略 `port` 和 `listen`。 |
| 访问端 laptop | [access.toml](examples/private/access.toml) | `[[access]]` 填写同一组 `provider`、`service` 和 `type`。`bind` 限本机回环地址，TCP 和 UDP 可使用相同端口号。 |

本机测试时将三个 TOML 文件复制到一个新的私有目录，生成两份不同的密钥。跨主机部署时修改网关的 `listen` 和两端的 `server`。网关保存两份密钥，每台客户端只接收自己的密钥。密钥通过可信渠道分发，避免放在网站目录。Docker 中的回环地址指向当前容器的网络命名空间。

```sh
# Work in a new private directory containing the three sample TOML files.
umask 077
set -C
openssl rand -base64 32 > studio.key
openssl rand -base64 32 > laptop.key

rfrps verify -c gateway.toml
rfrpc verify -c provider.toml
rfrpc verify -c access.toml
```

```sh
# Start each process in a separate terminal.
rfrps -c gateway.toml
rfrpc -c provider.toml
rfrpc -c access.toml

# An existing HTTP app on the provider's 127.0.0.1:8080 is enough for this check.
curl -fsS http://127.0.0.1:16000/
rfrpc st -c access.toml -t ptcp
rfrps proxies -t pudp
# Shows active flows only. A short HTTP request may have finished already.
rfrps conn -t ptcp -j
```

TCP 和 UDP 可以同时使用 8080 端口。验证 PUDP 时，在提供端运行第一段命令，在访问端运行第二段命令。如果已有 UDP 回显服务监听 8080 端口，跳过第一段即可。

```sh
# Provider. Start this one-shot UDP echo service next to the HTTP app.
python3 - <<'PY'
import socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    sock.settimeout(60)
    sock.bind(("127.0.0.1", 8080))
    data, peer = sock.recvfrom(65535)
    sock.sendto(data, peer)
PY
```

```sh
# Access client. Run within 60 seconds and check the returned bytes.
python3 - <<'PY'
import socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
    sock.settimeout(5)
    sock.connect(("127.0.0.1", 16000))
    sock.send(b"rfrp UDP")
    if sock.recv(65535) != b"rfrp UDP":
        raise SystemExit("Unexpected UDP response")
    print("UDP round trip OK")
PY
```

每个 UDP 来源使用独立的关联，空闲超时为 30 秒，支持空数据报和最大 65,507 字节的载荷。PTCP 保留 TCP 半关闭语义。

两个客户端分别决定自己到网关这一段的[压缩策略](#压缩)。例如，访问端使用 `auto`，提供端为服务设置 `off`，网关会将收到的压缩帧解压后转发给提供端，并按 `auto` 处理返回访问端的数据。两段策略相同时，网关可直接转发原帧。PTCP 直连后，两端都按访问端的策略收发。直连失败回退中转时，两段各自沿用原策略。PUDP 始终中转。

- 私有服务使用具名账户。`provider` 和 `allow` 填已认证账户名，同一账户的所有实例共享访问权限。独立双向 TLS 授权使用设备授权名，SSH 提供端使用 `ssh:NAME`。
- 使用 `rfrps id issue --private-only` 代替 `--ports` 可以签发没有公开端口权限的设备。显式关闭隧道加密时可用 `rfrps id scram --private-only`。这些方式均需网关显式授权私有服务。
- 同一提供端的服务名必须唯一。每条规则最多允许 64 个不同设备，不接受通配符。网关最多 1,024 条规则，每个客户端最多 64 个本机访问入口。`listening` 只表示本地入口在监听，网关会检查每次访问，提供端也可能离线。
- 参阅[隧道账户](#隧道账户)了解在线轮换和撤销。更改 VNET 接口设置后重启客户端。提供端可通过 `dynamic_services` 增删服务。访问端本机的其他进程也可以访问回环入口，请保留应用层身份验证。

### 重载网关私有规则

仅修改网关原配置或其分片中的 `[[private_services]]`。例如，在[网关示例](examples/private/gateway.toml)中把 `web` 的 `allow = ["laptop"]` 改为 `allow = []`，可以暂停该服务的全部访问，同时保留 `echo` 的 UDP 权限。用启动网关的系统用户执行下列命令。网关重载不依赖客户端的 `dynamic_services`。

```sh
rfrps verify -c gateway.toml
rfrps reload priv --dry-run -j
# Replace PREVIEW_ID with data.previewId from this gateway.
rfrps reload private --if-preview PREVIEW_ID
rfrps info -j
rfrps conn -t ptcp
```

- `private` 可简写为 `priv`。`--dry-run` 显示规则差异和当前受影响的连接数。详情最多列出 64 条变更，`changesTruncated` 为真时请核对完整文件。预览编号覆盖完整规则及当前私有规则版本，连接数量随流量变化。
- `affectedConnections` 包含已开始等待提供端回复的请求和已建立的连接。仍在提供端队列中、尚未开始处理的请求不计入，撤权后这些旧请求会失效。
- `--if-preview` 只应用核对过的策略。文件错误、混入其他设置修改或预览编号过期时，网关保留当前策略。单纯调整规则或名单顺序不会增加版本号。用 `rfrps info -j` 查看 `data.config.privateRevision` 和 `privateRules`。超时先核对版本和连接，已发布的撤权不会因清理超时自动恢复。
- 移除某台设备的授权会终止它到该服务的中转、直连及 UDP 会话。删除整条规则会阻止所有访问和该服务的新注册，已在线的提供端可以保留注册。恢复规则后，仍在线的两端可以再次发起连接。设备重连时，网关会重新检查它申报的全部访问目标。
- PTCP 和 PUDP 可用 `allow = []` 暂停授权，保留服务定义和提供端注册资格。SSH 命名服务需保留与编号匹配的规则。VNET 规则仍要求恰好一个对端，要暂停链路可移除该规则。修改客户端虚拟网卡参数需重启。
- 关闭 `direct` 会终止直连及其协商，已在中转的连接继续传输。新请求按访问端的 `path` 选择路径。`direct_ports` 必须在启动时配置。即使关闭最后一条直连规则，观测端口也保持监听。要关闭端口，删除 `direct_ports` 后重启网关。

### 重载私有访问入口

在访问端的主配置顶部启用 `local_reload = true` 和 `dynamic_services = true`，再启动 `rfrpc`。网关和访问端须使用支持访问检查的当前源码版本。保持客户端在线，修改 `[[access]]` 或其所在分片。例如，将示例中 `web` 的 `bind` 改为 `"127.0.0.1:16001"`，保留 `echo` 的 UDP 端口 16000。

```sh
rfrpc verify -c access.toml
rfrpc reload -c access.toml --dry-run -j
# Use the preview_id from the previous command.
rfrpc reload -c access.toml --if-preview PREVIEW_ID
rfrpc info -c access.toml -j
```

- 预览只做本地检查。`access_changes.removed` 和 `access_changes.added` 分别列出撤销和新增的入口，替换会同时出现在两组。预览后修改了配置，请重新预览。
- 应用时，网关核对设备能否访问指定的提供端、服务和协议。网关不会收到本地回环地址。新端口被占用、设备未获授权或同批公开映射被拒绝时，原配置和已有连接继续工作。
- 移除入口、更换端口、服务或 `path` 会关闭该入口的旧连接和 UDP 会话。其他入口继续工作。只调整顺序或把默认策略写出来会保留已有连接。
- 查看 `rfrpc info` 中的 `target_revision` 和 `access` 核对结果。断线重连使用进程内上次生效的配置。重启进程会重新读取磁盘文件，失败的编辑也需修正或还原。

### 可选的私有 TCP 直连

三端均需使用 v0.1.1 之后的当前源码。每个请求都经过网关授权。私有 TCP（`ptcp`）默认使用 `path = "auto"`，私有 UDP（`pudp`）当前只支持中转。选路策略写在访问端对应的 `[[access]]` 中。

| PTCP 策略 | 新连接的选路顺序 | 无法直连时 |
|---|---|---|
| `auto`（默认） | 优先局域网直连，再尝试外部 UDP 映射直连 | 通过网关中转 |
| `direct` | 优先局域网直连，再尝试外部 UDP 映射直连 | 关闭请求，禁止中转 |
| `relay` | 只走网关中转 | 跳过所有直连探测 |

在上面的 `web` 示例中，保留账户密钥和授权规则。在 [gateway.toml](examples/private/gateway.toml) 顶层设置 `direct_ports = [7444, 7445]`，对应的 `[[private_services]]` 中设置 `direct = true`。在 [provider.toml](examples/private/provider.toml) 对应的 `ptcp` 服务中也设置 `direct = true`，然后重启这两个进程。[访问端](examples/private/access.toml) 可以省略 `path`。网关或提供端未允许直连时，`auto` 走中转，`direct` 拒绝请求。

直连要求 TLS 1.3。实际使用显式代理或环境代理或显式关闭 TLS 时，提供端应保持直连关闭，访问端的自动模式使用中转，配置仅直连会报错。网关选择两个不同的 1024–65535 UDP 端口，避开控制和管理端口。如需映射直连，请在网关同一 IP 上开放两个同号端口，Docker 可添加 `-p 7444:7444/udp -p 7445:7445/udp`。无需公共 STUN 服务。

1. 网关观察到两个已认证端点使用相同的 IPv4 出口或同一 IPv6 `/64` 前缀时，先尝试局域网路径。每端最多提供 8 个私有 IPv4 或 IPv6 ULA 地址，优先使用通往网关的本地地址。只尝试双方网段都匹配的地址对，最多 3 对。双方以单跳 UDP 交换随机挑战，再用临时证书完成双向 QUIC 认证。每次局域网握手最多等待 700 毫秒。成功后跳过外部映射观测。
2. 局域网不可用时，每端最多选择 3 个与网关地址族相同的本地源地址，并行探测网关的两个 UDP 端口。每个套接字单独验证，两个端口看到的映射必须一致。有多个稳定映射时，先验证候选路径能否双向传递 1,200 字节的数据报，最多检查 6 个组合。每轮地址观测最多 900 毫秒，映射直连握手最多 2 秒。握手失败且仍有候选和时间时，用新套接字重新观测并尝试另一组出口，最多重试一次。
3. 两种直连都不可用时，`auto` 使用已授权的网关连接和同一个后端。失败后的 5 秒内，该入口跳过探测，冷却结束后的新请求再尝试直连。其他设为 `direct` 的入口仍会立即尝试。路径在发送业务数据前确定。已建立的连接中断或网关授权失效时关闭该连接，不跨路径重放数据。

多网卡无需额外开关。配置 `transport.source_ip` 后只使用该源地址，实际出口取决于系统路由。网关和授权对端可能获知部分内网地址或映射地址。需要避免交换地址时，选择 `path = "relay"`。网关的直连协商总时限为 8 秒。控制流损坏或协商超时会关闭本次请求。

**升级提示**　网关、提供端和访问端请使用同一版本的原生程序。指定 `relay` 可以跳过直连探测，仍然要求各端原生协议兼容。

在访问端执行 `rfrpc info -c access.toml -j` 查看 `access[].routing`。完成选路后，`last_path` 显示 `lan`（局域网直连）、`direct`（映射直连）、`relay`（中转）或 `refused`（拒绝）。`direct` 总数包含 `lan`，主动选择仅中转不会增加 `fallback`。`last_failure` 可区分 `disabled`（未启用）、`mapping_changed`（映射变化）、`discovery`（观测失败）、`handshake`（握手失败）、`address_family`（地址族不匹配）和 `cooldown`（冷却中）。网关只统计实际中转的业务流量，提供端统计已完成的传输，包含直连流量。

## 虚拟网络

使用 `type = "vnet"` 可以让两台已授权的客户端通过虚拟 IP 双向通信，网关不开放公网业务端口。对端可以访问虚拟接口上的服务，包括监听所有地址的服务。请配置主机防火墙并保留应用层认证。只需访问单个服务时优先使用 PTCP 或 PUDP。

三端都需要使用当前源码构建。Linux 客户端需要 TUN 设备及网络管理权限。Docker 中的虚拟网卡属于客户端容器的网络命名空间。Linux 容器专项使用 `--device /dev/net/tun --cap-add NET_ADMIN`，客户端进程还需实际持有该权限。网关不需要这两项。macOS 有 TUN 实现，本轮未验证。其他平台的客户端会拒绝此配置。

1. 按[私有 TCP 和 UDP](#私有-tcp-和-udp) 的步骤生成 `studio.key` 和 `laptop.key`。网关保存两份密钥，每个客户端只保存自己的密钥。
2. 分别复制下表中的三份示例，将所需密钥放在对应配置旁。修改**两个客户端**的 `gateway.example.net`，选择与网关、本机网卡和现有路由均不重叠的网段。
3. 分别执行 `rfrps verify -c gateway.toml`、`rfrpc verify -c provider.toml` 和 `rfrpc verify -c access.toml`。离线检查不会创建网卡。检查通过后，去掉 `verify` 启动对应进程。
4. 运行 `rfrpc info -c access.toml -j`，查看 `vnet.online_peers` 和 `vnet.peer_errors`。若防火墙允许 ICMP，在 laptop 执行 `ping -c 3 10.223.189.1`，在 studio 执行 `ping -c 3 10.223.189.2`。否则访问绑定到对端虚拟地址的业务服务。网关上用 `rfrps conn -t vnet` 查看归属。

| 文件 | 配置 |
|---|---|
| [gateway.toml](examples/vnet/gateway.toml) | 每条 `[[private_services]]` 设置一个 `provider`、一个 `service`，`allow` 只允许一个其他设备身份。多对端使用不同服务名分别授权。 |
| [provider.toml](examples/vnet/provider.toml) | 在 `[vnet]` 下用 `address = "10.223.189.1/24"` 设置本机地址和网段。`[[services]]` 填写 `peer = "10.223.189.2"`，省略 `target`、`port` 和 `listen`。 |
| [access.toml](examples/vnet/access.toml) | 本机地址填 `10.223.189.2/24`。`[[access]]` 匹配提供端和服务名，填写 `peer = "10.223.189.1"`，省略 `bind`。访问端负责维护链路，断开后自动重连。 |

每个客户端使用一张 MTU 为 1420 的虚拟网卡。选择一个私有 IPv4 网段或 IPv6 本地唯一地址网段，例如 `fd62:624::1/64` 和 `fd62:624::2/64`。对端地址不带前缀，每个对端地址只能配置一次。要求 TLS 1.3。访问端默认使用 `auto`，示例中的网关和提供端尚未启用直连，因此实际走中转。如需直连，按[私有 TCP 直连](#可选的私有-tcp-直连) 配置网关和提供端。访问端可设为 `path = "direct"` 禁止中转，或设为 `path = "relay"` 跳过探测。每条链路只允许本机虚拟地址与指定对端地址之间的包，不转发其他主机的流量。

客户端的 `vnet` 状态显示当前会话的 IP 收发字节数、丢包数和在线对端。地址不匹配时链路不会上线，请核对两端配置。修改虚拟地址和对端需要重启客户端。客户端停止或失去网关会话时会回收虚拟网卡和对应路由。

## 共享 HTTP 和 HTTPS 端口

沿用上面的示例配置和 8080 上的 HTTP 服务。访问者到网关、客户端到内网服务都使用 HTTP，**rfrps 和 rfrpc 之间的控制连接及每条工作连接仍默认使用 TLS 1.3**。隧道加密只保护中间这一段，两端的 HTTP 仍是明文。修改业务类型、路由、压缩或网站证书都不会关闭隧道加密。

```toml
# Append to rfrps.toml. Allow TCP 6000 in the gateway policy.
[[routes]]
type = "http"
host = "app.example.test"
port = 6000
client = "studio"
service = "web"
# Optional. Enable only if the origin returns 2xx for this path.
# health_path = "/ready"
# replicas = [{ client = "studio-2", service = "web" }]
```

```toml
# Replace the example [[services]] in rfrpc.toml. Keep client_id = "studio".
[[services]]
name = "web"
type = "http"
port = 6000
target = "http://127.0.0.1:8080"
```

```sh
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
# Start both peers, then make an HTTP request without changing DNS.
curl --resolve app.example.test:6000:127.0.0.1 http://app.example.test:6000/
rfrps proxies --domain app.example.test -j
```

### 选择在哪里解密 HTTPS

两端的 `type` 描述**访问者使用的协议**，`target` 的协议前缀决定**客户端如何访问内网后端**。隧道证书、管理页证书、网站证书各自独立。隧道自动生成的证书不能用于对外网站。

| 访问场景 | 网关 `[[routes]]` | 客户端 `[[services]]` |
|---|---|---|
| HTTP | `type = "http"` | `type = "http"`，`target = "http://127.0.0.1:8080"` |
| HTTPS 在网关解密 | `type = "https"`，填写 `cert_file` 和 `key_file` | `type = "https"`，`target = "http://127.0.0.1:8080"` |
| HTTPS 由后端解密 | `type = "https"`，省略两个证书字段 | `type = "https"`，用不带协议前缀的 `target = "127.0.0.1:8443"` 指向支持 TLS 的后端 |
| HTTPS 在客户端解密 | `type = "https"`，省略两个证书字段 | `type = "https"`，填写 `cert_file` 和 `key_file`，`target = "http://127.0.0.1:8080"` |

解密后如需重新加密到后端，改用 `target = "https://origin.example.net:8443"`。rfrpc 使用系统信任根或 `services.ca_file` 指定的 PEM 根证书校验后端证书和主机名。不带协议前缀的地址按原样转发收到的数据。需要按 HTTPS 请求路径分流时，把网站证书和私钥放在网关。

### 网关路由字段

| `[[routes]]` 字段 | 作用 |
|---|---|
| `type`、`port` | 必填。每个 TCP 端口选择 HTTP、HTTPS 透传或 HTTPS 网关解密中的一种。监听地址由 `proxy_bind` 决定。记得授权该端口，Docker 部署时还需在隧道端口之外单独发布业务端口。 |
| `host` | 必填域名。精确匹配优先于 `*.example.test`，通配符只匹配一级。网关解密时要求精确域名、SNI 与 Host 匹配，同域名和端口的所有路径使用相同证书文件。 |
| `path` | 默认 `"/"`。按路径段选择最长前缀。`/api` 匹配 `/api/users`，不匹配 `/apix`。转发时保留原路径。透传只支持 `"/"`。 |
| `user` 或 `client`、`service` | 具名账户使用 `user = "office"`。采用全局授权的实例、独立设备授权或 SSH 身份使用 `client`。每个目标和副本二选一，服务名、类型及端口也要一致。 |
| `cert_file`、`key_file` | 同时省略时按 SNI 透传。两项均填写 PEM 文件时由网关解密 HTTPS，支持 HTTP/1.1 和 HTTP/2。 |
| `basic_auth` | 仅网关解密 HTTPS 时可选，写作 `{ user = "viewer", password = "REPLACE_ME" }`。网关验证后移除凭据。 |
| `replicas` | 其他客户端、服务名和可选权重，含首个成员最多 32 个。 |
| `health_path` | 通过隧道发送 HTTP GET，仅 2xx 视为成功。超时、间隔和阈值见[健康检查](#负载均衡与健康检查)。透传不支持。 |

HTTP 或网关解密的 HTTPS 会重建 `X-Forwarded-For`、`X-Forwarded-Host` 和 `X-Forwarded-Proto`。找不到路由返回 404。路由匹配但无可用后端时返回 503，不回退到更短的路径。网关等待后端响应头的上限是 60 秒，包含上传时间。可在管理页的映射详情查看域名、路径和健康状态。

网关最多支持 64 个共享端口、1,024 条规则、合计 2,048 个成员绑定。客户端可通过 `dynamic_services` 增删映射。改变客户端解密位置需重启客户端。

### 在线更新共享路由

在当前源码构建的原生网关上，修改原配置或分片里的 `[[routes]]`，用运行网关的系统用户执行 `rfrps reload routes`。也可用 `route` 或 `rt` 简写。使用本节的 HTTP 示例时，保留 `app.example.test` 的原规则，追加以下规则即可让同一服务同时接收第二个域名。

```toml
# Append this rule to the gateway configuration.
[[routes]]
type = "http"
port = 6000
host = "api.example.test"
client = "studio"
service = "web"
```

```sh
# Verify the edited file and review the proposed changes.
rfrps verify -c rfrps.toml
rfrps reload rt --dry-run -j

# Replace PREVIEW_ID with data.previewId from the same gateway.
rfrps reload routes --if-preview PREVIEW_ID
rfrps info -j
rfrps proxy --domain api.example.test -j
curl -H 'Host: api.example.test' http://127.0.0.1:6000/
```

**生效范围**

- 保持监听端口集合、协议和 TLS 终止位置不变。可修改域名、路径、CONNECT 目标端口、后端成员、权重、调度策略、健康检查和访问认证。每个现有监听至少保留一条规则。增删监听、切换协议或 TLS 模式、更改 SSH 编号绑定需重启。
- 每个 HTTP 请求按当前规则分配，包括已有 HTTP/1.1 连接上的下一次请求和 HTTP/2 的新流。已分配请求继续使用原后端，已有 TCP、CONNECT、升级连接和透传流不会被迁移或主动断开。修改密码后，已经建立的隧道也会继续传输。
- 新增 HTTPS 域名时，证书必须覆盖该域名。网关会将路由与 SNI 证书表一起切换。复用原证书文件对时使用当前内存中的证书。已有站点的文件路径保持不变，文件内容更新使用 `rfrps reload vhost`。站点集合变化会使旧的换证预览失效。
- 在线服务移除最后一条关联规则后可以保留注册，但不会再收到新请求。恢复相同的设备、服务、协议和端口后可以继续使用该注册。客户端重新登录时仍须匹配有效规则。新增后端若尚未上线或健康检查尚未通过，暂时不会被选择。建议先添加新成员，确认可用后再删除旧成员。

**预览与回滚**

`--dry-run` 只预览，最多显示 64 条变更。`changesTruncated` 为真时应核对完整文件。认证变更只显示是否启用及是否发生变化。预览编号覆盖所有规则和相关证书版本。配置错误、超时未通过校验或预览失效时保留当前规则。用 `rfrps info -j` 的 `data.config.routesRevision` 和 `sharedRoutes` 核对生效版本与规则数。需要回滚时恢复原配置并重新预览、应用。

### 在线更换站点证书

当前源码支持在 `rfrps` 运行期间更换由网关解密的 HTTPS 和加密 TCPMUX 入口证书。使用启动网关的系统用户操作。先保留旧证书链和密钥的安全副本，把新 PEM 文件部署到当前站点的 `cert_file` 和 `key_file` 路径，再预览和应用。

```sh
# Check the current identities before replacing the files.
rfrps cert

# Deploy the complete PEM files at their original paths, then preview.
rfrps reload vhost --dry-run -j

# Use data.previewId from that preview.
rfrps reload vhost --if-preview PREVIEW_ID
rfrps info -j
rfrps cert -j
```

- `reload vhost` 重新读取所有站点的证书链与私钥。命令不会重新加载路由文件，也不会定时扫描证书。直接执行 `rfrps reload vhost` 可在一次校验后应用。自动签发工具可在所有文件完成部署后调用此命令。
- 证书链按叶证书、中间证书的顺序存放。网关检查有效期、私钥匹配、服务端用途和已提供的相邻证书签名。访问者仍需验证证书信任链。HTTPS 按每个端口的精确域名检查证书覆盖范围。同域名的不同路径共享一份证书。
- 加密 TCPMUX 每个端口使用一份代理入口证书。`host` 是 CONNECT 的目标域名。新证书须保留启动证书中所有 DNS 和 IP 类型的主题备用名称（SAN），可增加其他名称。
- 任一项失败时整批保留当前证书。替换成功后，新握手使用新证书，已有的 HTTP/1.1、HTTP/2 和 CONNECT 连接继续工作。HTTPS 透传、客户端解密、管理页面和隧道 TLS 均不受影响。隧道证书使用单独的 `rfrps reload tls` 命令。
- `rfrps cert -j` 的 `data.sites` 列出端口、域名、有效期、叶证书与证书链的 SHA-256 摘要。监控页显示最早到期的站点证书日期。`rfrps info -j` 的 `data.config.vhostTlsRevision` 和 `data.last_vhost_reload` 可用于核对结果。仅证书链变化也会增加版本号。文件内容未变时版本号保持不变。
- 预览后再次更换证书链会使旧编号失效。需要回滚时，在原路径恢复仍然有效的旧文件，重新预览并应用。失败时请修复磁盘文件，避免下次重启无法加载。

## 共享 TCP 入口

为多个固定 TCP 目标共用一个 HTTP/1.1 CONNECT 入口。沿用本页开头的本机示例，保持网关监听回环地址。下面的配置与共享 HTTP 示例二选一。

```toml
# Append to rfrps.toml. The example binds only on loopback.
[[routes]]
type = "tcpmux"
port = 6000
# Only this CONNECT authority can select the service.
host = "app.example.test"
connect_port = 80
client = "studio"
service = "app"
# Optional HTTPS proxy. Use the same proxy certificate on this whole listener.
# cert_file = "proxy.crt"
# key_file = "proxy.key"
# basic_auth = { user = "viewer", password = "REPLACE_WITH_A_UNIQUE_PASSWORD" }
```

```toml
# Replace the sample client service. Keep client_id = "studio".
[[services]]
name = "app"
type = "tcpmux"
port = 6000
# Only rfrpc dials this private address.
target = "127.0.0.1:8080"
```

```sh
# Start both peers with a local HTTP server on port 8080.
curl --noproxy "" --proxy http://127.0.0.1:6000 --proxytunnel http://app.example.test/
rfrps proxies -t tcpmux -j
rfrps conn -t tcpmux
```

`port` 是网关监听端口，`host` 和 `connect_port` 共同决定转发到哪条服务。客户端的目标可以是固定的 `主机:端口` 或 `unix:/路径`。网关不会根据访问者提供的地址发起拨号。添加其他服务时，重复两端的配置段，使用新服务名和不同的请求域名或目标端口。支持 `replicas` 和一级通配域名。精确域名优先匹配该域名的所有端口。省略 `path` 和 `health_path`。

明文代理仅建议在可信网络内使用。对外提供服务时，配置匹配**代理域名**的网站证书，在每条需要保护的路由设置 `basic_auth`，访问者使用支持 HTTPS 代理的客户端。代理凭据要求启用入口 TLS。内网服务只收到隧道业务数据。网关与客户端之间的隧道仍独立使用默认 TLS 1.3。

CONNECT 的请求目标和 HTTP Host 都要填写相同的域名及非零端口。后端连接成功后网关才返回 200。凭据错误返回 407，目标未配置返回 404，没有可用成员时返回 503，选中的后端连接失败时返回 502。

## 负载均衡与健康检查

一个入口有多个后端时，在网关的 `[[routes]]` 中指定成员。普通 TCP 服务仍使用 `type = "tcp"`，不配置共享规则时沿用独占端口。下面的 TCP 规则和其他使用 6000 端口的示例二选一。两台客户端各运行一份服务，分别在配置文件顶部设置 `client_id`。需要分别授权时，为各端配置独立账户，并将主后端、各副本的 `client` 换成 `user`。

```toml
# rfrps.toml. Append this rule to the sample gateway.
[[routes]]
type = "tcp"
port = 6000
client = "studio"
service = "web"
weight = 2
replicas = [{ client = "studio-2", service = "web", weight = 1 }]
# Optional override. The default for TCP is least_conn.
# balance = "round_robin"

# Optional. Enable only when the backend accepts short probe connections.
[routes.health]
interval_secs = 5
timeout_ms = 3000
failures = 2
successes = 1
```

```toml
# Replace the sample service in each rfrpc.toml.
# Set client_id at the TOP of each file to "studio" or "studio-2".
[[services]]
name = "web"
type = "tcp"
port = 6000
target = "127.0.0.1:8080"
```

| `balance` | 适用场景 | 调度方式 |
|---|---|---|
| `round_robin` | HTTP、网关解密 HTTPS 的默认值 | 按请求进行平滑加权轮询。等权时依次分发。 |
| `least_conn` | TCP、HTTPS 透传、TCPMUX 的默认值 | 将各成员排队、建连和转发中的任务数除以权重，选择结果最小的成员。相同时用平滑加权轮询。HTTP 按请求计算。在线切换到此策略后，仍会计入同一后端切换前接收的未完成任务。 |
| `ip_hash` | 需要同一来源尽量命中同一成员时显式选择 | 按网关实际看到的来源 IP 和成员身份做加权哈希。端口变化不影响选择。多个用户共用 NAT 或上游代理时可能集中到一个成员。 |

`weight` 为 1–1000 的整数，默认 1。它表示相对处理能力，不能保证固定带宽或精确请求比例。每组最多 32 个成员。离线、未通过健康检查或等待队列已满的成员不参与调度。已建立的连接继续使用原后端，不重放业务数据。所有成员都不可用时，HTTP 返回 503，普通 TCP 关闭新连接。

- TCP 路由按需添加 `[routes.health]`。网关通过认证后的控制连接要求客户端拨号到其配置的目标，成功建立连接后立即关闭。支持直接 TCP 目标和 Unix 套接字。该检查只验证可连接性。只在进程内处理的服务应省略 TCP 探测。
- 在 HTTP 和网关解密的 HTTPS 规则下设置 `health_path = "/ready"`，网关经隧道发送 GET，仅 2xx 成功。仅设置路径时失败一次即摘除。增加 `[routes.health]` 后使用表中策略。请将 `health_path` 与 `balance` 写在 `[routes.health]` 之前。
- `interval_secs` 为每次检查结束后的间隔，范围 1–3600 秒。`timeout_ms` 为单次超时，范围 100–10000 毫秒。`failures` 和 `successes` 为连续失败和连续成功阈值，范围 1–100。示例值即该表的默认值。启用检查时，新会话达到成功阈值才接收流量。
- HTTP 探测收到响应头后即结束。超时或探测规则被替换时，网关会取消旧探测。探测和空闲工作连接不计入 `least_conn` 的负载。两端更新后，HTTP 探测也不计入客户端业务统计，仍受隧道并发和带宽限制。
- 用 `rfrps proxies -p 6000 -j` 查看 `routes` 中的策略、权重和健康状态。管理页的映射详情显示相同信息。现有监听上的健康策略可以[在线更新](#在线更新共享路由)。

### 从客户端查看路由健康状态

两端使用当前源码构建。在客户端执行以下命令。普通 `rfrpc st` 和 `rfrpc info` 只读本机状态，增加 `-H` 或 `--health` 后，客户端会向当前网关查询该会话的路由健康结果。查询不会额外拨号到后端或发送 HTTP 探测。

```sh
rfrpc st -H
rfrpc st web -H -c rfrpc.toml
rfrpc status -t http --health -j
```

`STATUS` 是映射的注册状态。`HEALTH` 是网关按最近一次探测和连续阈值作出的判断。一个服务可以对应多条域名或路径规则，右侧四列分别统计各状态的规则数。例如 `running / mixed` 且 `HEALTHY=1`、`UNHEALTHY=1` 表示服务仍在注册，两条规则中一条通过，一条未通过。到网关查询 `rfrps proxies -j` 可以定位具体规则。

| HEALTH | 含义 |
|---|---|
| `healthy` / `unhealthy` | 所有关联规则均通过或均未通过健康检查。 |
| `pending` | 等待首次达到连续成功或失败阈值。 |
| `mixed` | 同一服务的多条路由状态不一致，包括部分规则未开启探测的情况。 |
| `unchecked` | 未配置探测，或该服务使用独占端口、UDP 或私有转发。 |
| `unrouted` | 共享映射仍在注册，网关已没有匹配它的规则。 |
| `suspended` / `offline` | 端口被暂停，或客户端当前没有在线会话。 |
| `unavailable` | 查询超时、对端不支持查询或会话正在切换。稍后重试。 |

`-j` 在每个提供端服务下增加 `route_health.state`。有共享路由结果时还会返回 `healthy`、`unhealthy`、`pending` 和 `unchecked` 四个计数。本地私有访问入口只显示监听状态。查询最长等待网关 2 秒，`unavailable` 时不沿用旧数据。

## 向后端传递来源地址

HTTP 和网关解密的 HTTPS 自动重建转发头。只有后端已启用 PROXY 协议解析时，才在客户端的 `[[services]]` 下添加 `proxy_protocol = "v2"`。省略时不会插入额外字节。需要启用隧道 TLS，修改后重启客户端。

- TCP、Unix 流套接字、TCPMUX、HTTPS 的 SNI 透传和 TCP 端口的客户端 TLS 转明文支持 `"v1"` 或 `"v2"`。每条连接在首个业务字节前写入一次。SNI 透传时，PROXY 头位于 TLS ClientHello 之前。
- 原生 UDP 只支持 `"v2"`，每个数据报都携带来源和目的地址。含头超过 65,507 字节时整包丢弃。网关绑定通配地址时目的 IP 为监听地址，想得到具体目的 IP 请配置明确的 `proxy_bind`。
- 私有 PTCP、PUDP 仅标记访问设备，不插入公开来源头。

## 带宽限制

两端可以分别设置上限。下面两段配置均为可选项。

```toml
# rfrpc.toml. Replace the sample service.
[[services]]
name = "web"
type = "tcp"
port = 6000
target = "127.0.0.1:8080"
# One budget for all connections and both directions of this service.
bandwidth_limit = "2 MiB/s"
```

```toml
# Append to rfrps.toml. Does not open or grant the port.
[[port_limits]]
port = 6000
# All services on this port share the total, even across clients.
bandwidth_limit = "8 MiB/s"
```

- 填写每秒字节数的正整数，或使用带 `B/s`、`KiB/s`、`MiB/s`、`GiB/s` 单位的正整数。省略表示不限速。拒绝零、小数及未知单位。
- 网关按端口号合计，所有客户端、路由及同号 TCP 和 UDP 共享额度。客户端按服务单独限速。两端设置同时生效。每份额度由上下行共享，最多积累一秒的突发额度。
- 按原生工作连接编解码器收发的业务字节计量，使用 Zstandard 压缩前的大小。包含转发的 HTTP 头、健康探测和透传的 TLS 报文，排除隧道帧头、隧道加密开销和控制消息。
- 流式传输会等待额度恢复。UDP 额度不足时整包丢弃，空数据报按 1 字节计。每秒额度至少应能容纳预期的最大数据报。
- `rfrpc info -j` 显示 `bandwidth_bytes_per_second` 和 UDP 的 `rate_limited_packets`。`rfrps info -j` 显示 `portLimitsBytesPerSecond`。`rfrps proxies -t udp -j` 的 `udp.rate_limited_packets` 是网关因限速丢弃的包数。修改已有上限需重启对应进程。仅重载目标地址不会重置服务额度。

## 内置后端

从下面选择**一个**示例替换客户端的 `[[services]]` 段。示例共用同一个网关端口，请保持网关入口仅监听回环地址。

### HTTP 桥接

```toml
[[services]]
name = "web"
listen = ":6000"
target = "http://127.0.0.1:8080"

[services.http]
# Optional HTTP settings for a dedicated port or a shared web route.
host_header_rewrite = "app.example.net"
# Re-evaluate the target for each request on a persistent connection.
target_per_request = true

[services.http.request_headers]
X-Forwarded-By = "rfrpc"
```

使用 `http://` 或 `https://` 目标时可以增加下表的选项。`cert_file`、`key_file` 和 `ca_file` 直接写在 `[[services]]` 内，放在 `[services.http]` 之前。

| `[services.http]` 下的字段 | 默认值 | 作用 |
|---|---|---|
| `enable_http2` | 客户端解密时为 `true` | 允许通过 ALPN 协商 HTTP/2。仅客户端解密时可填。 |
| `backend_http2` | `false` | 使用 HTTP/2 访问后端，需后端支持。 |
| `host_header_rewrite` | 空 | 改写 Host，如 `"app.example.net"`，不改变拨号地址。 |
| `request_headers` | 空表 | 字符串键值对。Host 使用上一项设置。拒绝 Content-Length、Upgrade 等消息分帧和连接控制头。 |
| `target_per_request` | `false` | 依赖 `local_reload = true`。重载目标后，已有 HTTP 连接上的新请求使用新后端，在途请求仍由原后端处理。 |

### 静态文件

```toml
[[services]]
name = "docs"
port = 6000

[services.files]
# Create public/index.html beside the client configuration.
root = "public"
strip_prefix = "docs"
list_directory = false
# Set both credentials together if the site needs HTTP Basic authentication.
# user = "reader"
# password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
```

`services.files.root` 必须是已有目录。上例把 `/docs/index.html` 映射到 `public/index.html`。`strip_prefix` 默认为空，填写相对 URL 前缀，首尾不要加斜杠，路径段不能为 `.` 或 `..`。`list_directory` 默认 `false`。`user` 和 `password` 默认均为空，设置时需成对填写，用户名不能包含冒号。密钥不能放在 `root` 内。

### HTTP 与 SOCKS5 正向代理

```toml
[[services]]
name = "restricted"
listen = ":6000"

[services.forward]
# Change to "socks5" for a SOCKS5 TCP proxy. Omit services.target.
protocol = "http"
user = "operator"
password = "REPLACE_WITH_A_UNIQUE_PASSWORD"
allow_targets = ["127.0.0.1:8080", "[::1]:8080"]
max_connections = 16
```

启动前替换示例密码，将代理限制在可信网络。访问者到网关的链路可能暴露密码。隧道加密仅覆盖 rfrpc 与 rfrps 之间的连接。

| `[services.forward]` 下的字段 | 默认值 | 作用 |
|---|---|---|
| `protocol` | 必填 | `"http"` 或 `"socks5"`。两种都需要凭据。 |
| `user`、`password` | 必填 | 均不能为空。HTTP 用户名不能含冒号。SOCKS5 两项各限 1–255 字节。 |
| `allow_targets` | 必填 | 非空 IP 与端口列表。域名解析结果也需命中列表。拒绝通配地址和端口 0。 |
| `max_connections` | `64` | 允许 1–65535 个并发连接。 |
| `ca_file` | 系统根证书 | 仅 `http`，用于绝对 HTTPS URL 的证书验证。CONNECT 透传 TLS。 |

### Unix 套接字与 TLS 转明文

相对路径从客户端配置目录解析。网关需授权示例端口。请勿直接暴露 Docker 管理套接字等特权接口。

```toml
# A TCP visitor reaches a Unix socket on a Unix client.
[[services]]
name = "unix"
port = 6001
target = "unix:echo.sock"

# Terminate visitor TLS on the client before opening the raw TCP backend.
[[services]]
name = "secure"
port = 6002
target = "127.0.0.1:9000"
cert_file = "visitor.crt"
key_file = "visitor.key"
```

在 Linux 上可使用 `target = "unix:@echo"` 连接抽象套接字。后端与客户端必须位于同一网络命名空间。要访问名为 `@echo` 的文件套接字，写 `target = "unix:./@echo"`。原生 TCP 健康检查使用同一套地址解析。

运行 `rfrpc st secure -T` 分别查看访问者 TLS 握手和后端 TCP 拨号的成功、失败与超时次数。`rfrpc st secure -T -j` 返回 `tls2raw` 字段。握手失败或超时时不连接后端。仅修改目标时保留当前注册的计数，移除并重新添加服务或重新登录后从零开始。

## 传输

| 传输配置项 | 默认值 | 可选值 |
|---|---|---|
| `transport.protocol` | `"tcp"` | 两端使用相同的隧道协议，可选 `"tcp"`、`"websocket"`（简写 `"ws"`）、`"wss"` 或 `"quic"`。业务类型独立配置。修改后重启两端。 |
| `transport.encryption` | `"required"` | 控制和工作流量默认受 TLS 1.3 保护。只有直接使用 TCP 时才能显式启用[明文 SCRAM](#明文-scram)。握手失败不会自动降级。 |
| `transport.websocket_path` | `"/rfrp"` | 仅用于 WebSocket 和 WSS，两端路径须一致。以 `/` 开头，最多 512 个字符，仅允许 ASCII 字母、数字、斜杠和 `-._~`，禁止连续斜杠、单独的 `.` 或 `..` 路径段和查询参数。 |
| `transport.multiplex` | TCP、WS 和 WSS 客户端 `false`，TLS 网关 `true` | 客户端决定是否申请复用，网关决定是否允许。QUIC 和 OIDC 始终复用。两端均需使用当前源码构建并开启 TLS 1.3。修改后重启对应端。 |
| `transport.pool_count` | 网关 `4`，客户端独立连接时为 `1`、复用时为 `0` | 整数 0–16。两端取较小值作为每个客户端的空闲工作连接上限。复用时预热的是同一隧道内的工作流。0 表示按需创建。 |
| `transport.compression` | `"auto"` | **仅客户端**。可选 `"auto"`、`"on"`、`"off"`，作用于新连接。详见[压缩](#压缩)。 |

### TCP 多路复用

短连接较多时，开启复用可以减少重复的 TCP 和 TLS 握手。在 **rfrpc.toml** 已有的 `[transport]` 表中启用复用。若已填写 `pool_count`，删除该项即可使用按需创建的默认行为。

```toml
[transport]
# Share one authenticated TLS 1.3 connection across this client's streams.
multiplex = true
```

新版 TLS 网关默认同时接受复用和独立连接。在 **rfrps.toml** 中设置 `multiplex = false` 可禁止复用。客户端明确申请复用而网关不支持时，注册会失败。[从 v0.1.1 升级](usage_zh.md#升级与回退)时请同时更新两端。明文 SCRAM 仍使用独立连接。

控制流、TCP 连接、不同来源的 UDP 数据和私有访问流共用一条已认证隧道。各条流独立控制收发速度，某个应用停止读取时，其他流仍可继续传输。底层 TCP 丢包时所有流都可能受到影响，隧道断开也会关闭其承载的全部流。需要隔离故障时可保留独立连接。客户端会重新登录并注册服务，已断开的业务连接需要应用自行重连。

在网关运行 `rfrps ts` 查看 TLS 和 MUX 列，或在客户端运行 `rfrpc info -j` 查看 `multiplexed`。管理页的客户端详情也会在诊断面板中显示复用状态。此选项与按 HTTP CONNECT 分流的 TCPMUX 服务类型互相独立。

### WebSocket 与 WSS

两端均需使用当前源码构建。每个网关监听地址选择一种传输协议。直连网关或通过四层负载均衡器透传 TLS 时，在两端已有的 `[transport]` 表中设置以下选项。

```toml
[transport]
# TLS 1.3 first, followed by an HTTP/1.1 WebSocket upgrade.
protocol = "wss"
websocket_path = "/edge/tunnel"
multiplex = true
```

通过按路径分流的 HTTP 反向代理时，两端设置 `protocol = "websocket"`。代理应使用 HTTP/1.1，保留原始路径以及 `Upgrade` 和 `Connection` 请求头。初始 HTTP 请求中的主机名和路径可见，请勿在路径中填写凭据。升级完成后，两端会在二进制 WebSocket 内建立 TLS 1.3，再进行客户端认证和业务传输。

使用 WSS 时，TLS 必须直达 rfrps。中间代理提前终止 TLS 会导致通道绑定或客户端证书校验失败。两种传输均支持自动证书、手动配置的网关证书和双向 TLS。使用自备证书时，如果 `server` 中的主机名与证书名称不同，客户端需要将 `server_name` 设为网关证书对应的名称。

### 出站代理

以下选项配置在当前源码构建的 **rfrpc.toml**，适用于所有连接网关的物理连接，包括预热和私有访问。默认直连并使用系统 DNS，需显式开启环境代理。客户端只在本地解析第一跳地址，各级代理负责连接下一跳的主机名或 IP 和端口。

| 客户端字段 | 默认值 | 含义 |
|---|---|---|
| `transport.source_ip` | 系统选择 | 本机单播 IP，省略端口。适用于 TCP、WebSocket、WSS 和 QUIC。 原生直连也会限制在这个源地址。 |
| `transport.dial_timeout_ms` | `10000` | 100–120000 毫秒。DNS、套接字连接、全部代理握手、协议升级和隧道认证共用这个时限，网关另有准入超时。 |
| `transport.dns_server` | 系统 DNS | 第一跳的 DNS 服务器，填写 IP 或 IP 加端口，省略端口使用 53。支持 `"192.168.1.1"`、`"[::1]:5353"` 或 `{ env = "RFRP_DNS" }`。 |
| `transport.proxy_from_env` | `false` | 允许从进程环境选择一个代理。显式代理表优先。 |
| `transport.proxy` | 直连 | 单表或按顺序排列的 1–4 个表。适用于 TCP、WebSocket 和 WSS。QUIC 配置此项会报错。 |
| `type` | 必填 | `"http"` 和 `"https"` 使用 CONNECT，也可选 `"socks5"`。 |
| `address` | 必填 | `主机:端口` 或 `[IPv6]:端口`。不含协议前缀、凭据和路径。 |
| `user`、`password_file` | 无 | HTTP Basic 或 SOCKS5 密码认证需同时设置两项。用户名和密码各为 1–255 字节，不含控制字符。密码文件只写一行。HTTP 用户名不能含冒号。 |
| `ca_file` | 系统信任根 | 仅 HTTPS 代理可用。指定验证代理证书的 PEM CA 文件，独立于网关证书。文件路径相对于客户端配置文件。 |

```toml
# Client only. Keep the gateway address in the top-level server field.
[transport]
protocol = "wss"
websocket_path = "/edge/tunnel"
dial_timeout_ms = 10000

[transport.proxy]
type = "https"
address = "proxy.example.com:8443"
user = "edge"
password_file = "proxy.pass"
# ca_file = "proxy-ca.pem"  # Set only for a private proxy CA.
```

如需多跳，将单个代理表替换为下面的两个表。第一跳连接第二跳，再由第二跳连接网关。

```toml
[[transport.proxy]]
type = "http"
address = "127.0.0.1:3128"

[[transport.proxy]]
type = "socks5"
address = "proxy.internal:1080"
```

**代理认证发生在网关 TLS 握手之前。** HTTP Basic 和 SOCKS5 密码认证在未加密的代理链路上会暴露凭据。请使用证书可信的 HTTPS 代理或另有保护的网络。任意一跳拒绝或超时，本次连接即停止，重试仍遵循已配置的路径。修改代理、密码文件、信任根或源 IP 后请重启 rfrpc。

#### 自定义 DNS 与环境代理

下面两个选项可以独立使用。将需要的字段加入已有的 `[transport]` 表。示例中的 DNS 和代理地址需要替换为实际地址。

```toml
[transport]
# Optional. Resolve only the gateway or the first proxy on this client.
dns_server = "192.168.1.1"
# Read the client's process environment at startup.
proxy_from_env = true
```

```sh
# Use the same environment for verification and startup.
export HTTPS_PROXY=https://proxy.example.com:8443
export NO_PROXY=localhost,127.0.0.1,.internal.example
rfrpc verify -c rfrpc.toml
rfrpc -c rfrpc.toml
```

**解析范围**　每个客户端实例独立选择 DNS。直连时解析网关地址，经过代理时只解析第一跳，后续域名由代理解析。IP 地址无需查询。显式 DNS 不使用系统 hosts，查询失败时不回退到系统 DNS。内网业务目标仍沿用原有解析方式。隧道证书校验仍使用配置的服务器名称。只改变 DNS 记录后，新的物理连接会重新查询。

**路由选择**　显式 `transport.proxy` 优先级最高，忽略环境中的代理及排除规则。未填写该表且开启 `proxy_from_env` 时，按下列顺序选取第一个非空变量。每个变量先查小写再查大写。

| 隧道 | 依次查找 |
|---|---|
| 默认 TLS TCP、WSS、QUIC | `HTTPS_PROXY` → `HTTP_PROXY` → `ALL_PROXY` |
| WebSocket、显式明文 TCP | `HTTP_PROXY` → `HTTPS_PROXY` → `ALL_PROXY` |

- 变量值使用 `http://host:port`、`https://host:port` 或 `socks5://host:port`，端口必填。可使用 `scheme://user:password@host:port`，凭据中的特殊字符按 URL 百分号编码。建议用显式配置和 `password_file` 管理凭据。需要私有 CA 或多跳时使用显式代理表。
- `NO_PROXY` 用逗号分隔，匹配配置的网关主机和可选端口。支持 `*`、IP、CIDR、`[::1]:7443` 及域名。`example.org` 和 `.example.org` 匹配本域及子域，`*.example.org` 只匹配子域。IP 和 CIDR 只匹配字面 IP，不为判断是否绕过代理而查询 DNS。
- 未设置代理变量或匹配 `NO_PROXY` 时直连。所选代理格式无效、认证失败或不可达时，客户端不会尝试其他代理或直连。QUIC 选中代理时拒绝启动。私有访问选中代理后，`auto` 走中转，`direct` 会报错。
- 用 `rfrpc info -j` 查看 `custom_dns`、`proxy_from_env`、`proxy_hops` 和 `proxy_source`。来源分别为 `direct`（直连）、`explicit`（显式代理）、`environment`（环境代理）和 `bypass`（命中排除规则）。修改 DNS 服务器、代理配置或进程环境后重启客户端。
- 在 Docker 中，将代理变量传入 **rfrpc 容器**。如果网关使用 Compose 服务名，保留 Docker DNS 或确保指定的 DNS 能解析该服务名。需要直连同网络的网关时，将它的服务名加入 `NO_PROXY`。

### QUIC

两端均需使用当前源码构建。修改 **rfrps.toml 和 rfrpc.toml** 中已有的 `[transport]` 表，保留网关地址、认证和业务映射。网关需要放通隧道端口的 UDP 入站流量，默认端口为 7443。

```toml
[transport]
# Use native QUIC streams over UDP. TLS 1.3 and multiplexing are mandatory.
protocol = "quic"
```

网关只为该隧道监听 UDP。每个客户端建立一条已认证连接，控制、工作和私有访问使用独立双向流。支持自动证书或自备证书配合 Token 认证，也支持双向 TLS。删除 `multiplex = false` 和 `encryption = "off"`。连接失败时不会自动切换协议。回滚时将两端改回 `protocol = "tcp"`，重新放通 TCP 端口并重启两端。

公开 UDP 映射中，长度不超过 1,200 字节且能装入当前路径的数据包优先使用 QUIC DATAGRAM，空包也可转发。超出容量的包以及开启压缩后达到 1 KiB 的包通过对应来源的可靠流发送。数据报可能丢失，也可能与其他包乱序到达。私有 UDP 两段均使用可靠流。业务端口保持各自的协议。

用 `rfrps ts -T quic -j` 和 `rfrpc info -j` 查看 `quic_datagrams`。两端分别统计交给本地发送队列的数据报数 `sent`、进入本地工作流队列的数量 `received`、接收时被本地拒绝的数量 `dropped`，以及通过可靠流发出的公开 UDP 包数 `stream_packets`。这些计数在重连时清零，无法反映网络丢包率。

### 压缩

压缩策略只在 **rfrpc.toml** 中配置，网关按每个客户端的设置执行。省略 `transport.compression` 和显式设置 `"auto"` 的效果相同。每条 `[[services]]` 省略 `compression` 时继承客户端默认值，显式填写则覆盖。发起私有访问时，访问端使用自己的传输配置。

| 模式 | 行为 |
|---|---|
| `auto` | 尝试 Zstandard 压缩，两个方向根据各自的实际收益独立调整。 |
| `on` | 对每个符合条件的数据块尝试压缩，即使之前的尝试收益很低。 |
| `off` | 直接发送原始数据，不尝试压缩。 |

`auto` 和 `on` 对至少 1 KiB 的业务数据块尝试 Zstandard 级别 1 压缩，仅在节省至少 10% 载荷时发送压缩结果。小于 1 KiB 的块和压缩器繁忙时收到的块按原样发送。控制消息始终不压缩。

`auto` 连续两次试压未达标后跳过两帧。如果下一次常规试压依然未达标，就跳过四帧，再失败则每次跳过八帧。只计算符合压缩条件的帧。相邻合格帧的原始载荷长度相差至少两倍时，每轮跳过期间最多提前试压一次。成功后立即恢复正常尝试，提前试压未达标则继续剩余的跳过计划。

以下客户端配置片段默认关闭压缩，只为公开日志服务开启自动压缩。对于已经加密、压缩或混有密钥和外部可控输入的数据，建议设置 `off`。

```toml
[transport]
compression = "off"

[[services]]
name = "public-logs"
port = 6000
target = "127.0.0.1:8080"
# Explicit auto overrides the client-wide off setting.
compression = "auto"
```

在启动时开启 `local_reload` 和 `dynamic_services` 即可[重载](#重载)客户端默认策略和服务覆盖值。新策略仅对新连接生效，已有连接和 UDP 来源关联沿用原策略。运行 `rfrps client --comp` 查看映射，运行 `rfrps conn --comp` 查看活动连接。命令详见[使用说明](usage_zh.md)。

## 连接密钥与 TLS

每个账户选择一种认证方式，同一个 TLS 1.3 入口可接收不同方法的账户。独立 mTLS 或显式明文 SCRAM 的 `[[grants]]` 与 `[auth]` 不能混用。参阅[隧道账户](#隧道账户)。

| 方案 | 网关 | 客户端 |
|---|---|---|
| Token | `[auth]` 或 `[auth.users.NAME]` | 在 `[auth]` 配置对应账户名和密钥 |
| Token 与自备网关证书 | 两端启用文件模式 TLS | 使用网关 CA 或系统根证书验证网关 |
| OIDC | 账户配置 `subject`，网关配置 `[auth.oidc]` 和文件模式 TLS | `[auth]`、`[auth.oidc]` 和文件模式 TLS |
| 账户 mTLS | 账户配置客户端公开证书或指纹，文件模式 TLS 指定客户端 CA | 在 `[auth]` 配置客户端证书和私钥，文件模式 TLS 配置网关信任根 |
| 独立双向 TLS | `[tls]` + `[[grants]]` | `[tls]` |
| 明文 SCRAM | `encryption = "off"` + `[[grants]]` | `encryption = "off"` + `[scram]` |

| 字段 | 要求或默认值 | 示例与说明 |
|---|---|---|
| `auth.name` | 仅客户端 | 精确选择一个账户，省略表示请求全局授权。 |
| `auth.method` | 有 Token 凭据时默认 `token` | 可选 `token`、`mtls` 或 `oidc`。Token 的四种来源只选一种。 |
| `auth.token_file` | 密钥文件 | `"connection.key"`。普通文件内仅放一行密钥，末尾可有 LF 或 CRLF，不能用符号链接。客户端重连时重新读取。网关通过 `rfrps reload users` 应用变更。 |
| `auth.token` | 内联密钥 | 直接填写网关生成的连接密钥。此时整份配置都需保密。 |
| `auth.token_env` | 环境变量 | `"RFRP_KEY"`。配置中只填变量名，变量值须满足下方连接密钥规则。 |
| `auth.token_command` | 外部命令 | 用数组填写程序绝对路径和参数。必须显式授权。 |
| `auth.allow_ports` | 仅网关，`["1024-65535"]` | 最多 1024 个字符串，例如 `["6000", "6010-6015"]`。端口 1–65535，范围含两端。`[]` 拒绝公开端口。控制端口、已启用的管理页和监控端口保留，还需确保业务端口未被占用。 |
| `auth.users.NAME` | 仅网关 | 最多 1024 个具名账户，凭据字段与全局授权相同。已启用的账户之间不能共用密钥、证书指纹或 OIDC 主体。 |
| `enabled` | 网关账户，默认 `true` | 设为 `false` 可禁用此账户。`[auth]` 下的 `enabled` 只控制全局授权，具名账户各自设置。 |
| `allow_ports` | 具名账户默认继承全局 | 取该列表与 `auth.allow_ports` 的交集，忽略超出部分并警告。交集为空或填写 `[]` 时仍可登录，但不允许公开映射。私有访问仍需额外授权。 |
| `cert_file`、`fingerprint` | 网关的 mTLS 账户 | 客户端的一张公开 PEM 叶证书或其 SHA-256 指纹，二选一。 |
| `previous_fingerprint`、`previous_der`、`renewal_der` | 具名 mTLS 账户 | `rfrps id renew-device` 成组生成的临时交付字段。参见[账户证书续期](#token-与-mtls-混合示例)。 |
| `auth.cert_file`、`auth.key_file` | mTLS 账户客户端 | 客户端证书链与私钥。 |
| `subject` | 网关的 OIDC 账户 | 配置的签发者下唯一的签名主体 `sub`。 |
| `tls.mode` | 账户自备证书时填 `"file"` | Token 自动证书时两端省略整个 `[tls]`。独立 mTLS 设备授权省略 `mode`。 |
| `tls.cert_file`、`tls.key_file` | PEM | 账户网关使用的证书和私钥。独立 mTLS 设备授权的客户端也用这两个字段。 |
| `tls.ca_file` | PEM | mTLS 网关用它验证客户端。客户端配置网关 CA 或启用系统信任根。 |
| `tls.use_system_ca` | `false` | 仅客户端。启用后省略 `ca_file`。 |

默认密钥由 32 字节随机数生成。新版也接受自定义文本，至少 16 个字符，最多 512 字节。拒绝纯数字、完整重复的短串、控制字符、首尾空白。推荐运行 `openssl rand -base64 32`，两端原样使用同一行输出，保留末尾的 `=`。旧版 43 字符密钥仍然有效。Token 模式使用 SCRAM-SHA-256-PLUS 和 TLS 1.3。不要把密钥放在命令参数里。

**Unix 文件权限**　程序自动生成的配置仍为 `0600`。下面的检查针对实际保存连接密钥的配置或 `auth.token_file`。v0.1.1 仍会拒绝组或其他人可写的密钥文件。

| 权限示例 | 当前源码行为 |
|---|---|
| `0600`、`0400` | 推荐用于私有凭据。 |
| `0640`、`0440` | 正常启动，无警告。只授权给可信用户组。 |
| `0644`、`0444` | 正常启动。其他用户可能读到密钥，命令行启动时提醒一次。 |
| `0660`、`0666`、`0777` | 警告后继续读取。其他用户可能篡改配置和连接密钥，请限制写权限。 |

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

### 隧道账户

当前源码支持全局授权和具名授权。隧道凭据只能用于接入网关，Web 登录和本地管理权限单独配置。

| 客户端选择 | 网关验证的凭据 | 可用公开端口 |
|---|---|---|
| 省略 `auth.name` | `[auth]` 中的全局凭据，未配置时拒绝登录 | 全局 `allow_ports` 范围 |
| `auth.name = "office"` | 仅 `[auth.users.office]` 中的凭据 | 全局与 office 授权的交集，office 未指定时继承全局范围 |

下例只启用具名授权。office 可以申请 6000–6099，home 无法发布公开映射。两者都需要单独的私有服务规则才能访问私有服务。

```toml
# Gateway with named accounts only.
[auth]
allow_ports = ["6000-6999"]

[auth.users.office]
token_file = "office.token"
allow_ports = ["6000-6099"]

[auth.users.home]
token_file = "home.token"
allow_ports = []
```

在私有目录分别运行 `openssl rand -base64 32 > office.token` 和 `openssl rand -base64 32 > home.token`，每个客户端只接收自己的密钥。自动 TLS 下运行 `rfrpc -s gateway.example.net --user office --key-file office.token -m 6000:8080`。首次注册成功后保存 `auth.name`、密钥文件路径和映射。省略 `--user` 时复用已有配置。首次连接时若未配置账户名，客户端会请求全局授权。本例未设置全局凭据，因此会拒绝该请求。

- **全局授权**使用 `[auth]` 下直接配置的凭据。单独设置 `allow_ports` 只限定可用端口，不开启全局授权。 启动时需要提供凭据或配置具名账户。如果暂不允许任何账户接入，可只在 `[auth]` 下设置 `enabled = false`。
- **具名授权**使用 `[auth.users.NAME]` 中的独立凭据。客户端填写 `auth.name` 后，只验证指定账户，认证失败不会回退到全局授权。名称区分大小写，允许 1–64 个 ASCII 字母、数字、点、下划线或连字符。TOML 中含点的名称需加引号。
- 自动 TLS 在证明密钥时已经使用账户名，请选用非敏感别名。需要在发送账户名之前验证网关时，请配置可信证书。
- 账户之间权限隔离。同一账户可连接多台实例 ID 不同的设备。共享路由使用 `user`，私有规则填写账户名。复用旧账户名前请先核对引用它的授权。
- 若各账户需要不同的认证方式，参见 [Token 与 mTLS 混合示例](#token-与-mtls-混合示例)。

禁用账户时把对应网关表的内容改为 `enabled = false`。轮换文件密钥时，先将新的独立密钥部署到对应客户端和网关，再重载网关用户。密钥变更会断开旧会话，客户端重连时重新读取文件。使用内联、环境变量或命令凭据的客户端需重启。提交前核对 `data.changes` 和 `retiredSessions`。

```sh
rfrps get users
rfrps usr office -j
rfrps client -u office
rfrps proxy -u office
rfrps conn -u office
rfrps ev -u office
rfrps verify -c rfrps.toml
rfrps reload users --dry-run -j
# Replace PREVIEW_ID with data.previewId after review.
rfrps reload users --if-preview PREVIEW_ID
rfrps info -j
```

网关重新读取启动时的文件。若预览后凭据、版本或受影响的会话变化，请重新预览。撤销账户会终止其会话。用 `data.config.usersRevision`、`usersEnabled`、`usersDisabled` 查看版本及账户数。新增 TLS 入口能力、更换 OIDC 签发者或修改外部命令需要重启。 若启用的账户仍被私有或共享路由引用，先核对预览警告，再用 `--if-preview` 提交。网关会提示将暂停和恢复的映射数量。

`rfrps users --user=` 查询全局授权，其 JSON 记录为 `user: null`。账户列表和会话详情最多显示 64 段有效端口范围，`allow_ports_truncated` 表示是否截断。网关仍执行完整范围。客户端详情、映射与事件页显示登录时确认的账户和认证方式。

### Token 与 mTLS 混合示例

将[网关](examples/accounts/rfrps.toml)、[office 客户端](examples/accounts/office.toml)和 [home 客户端](examples/accounts/home.toml)的配置复制到**新建的私有目录**。本机演示沿用[运行示例](#运行示例)中的 HTTP 应用，监听 `127.0.0.1:8080`。两个客户端都连接本机回环地址，按 `gateway.example.net` 校验网关证书，无需修改 DNS。

```sh
umask 077
set -C
rfrps id init --server-name gateway.example.net --out issuer
rfrpc id req --name office --out device
# Local lab only. Across hosts verify the CSR digest independently.
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --user --name office --ca issuer --csr device/agent.csr \
  --csr-sha256 "$digest" --ports 6000 --out issued
cp issuer/gateway.pem server.crt
cp issuer/gateway-key.pem server.key
cp issuer/ca.pem ca.crt
cp issued/agent.pem office.crt
cp device/agent-key.pem office.key
openssl rand -base64 32 > home.token
rfrps verify -c rfrps.toml
rfrpc id check -c office.toml --grant issued/grant.toml
rfrpc verify -c office.toml
rfrpc verify -c home.toml
```

网关已经用 `office.crt` 中的公开叶证书绑定 `office` 账户。保留 `issued/grant.toml` 用于核验和续期，直接追加会造成账户重复。也可以将 `cert_file` 换为 `fingerprint`，执行 `openssl x509 -in office.crt -noout -fingerprint -sha256`，只复制 `=` 右侧的指纹值。

```sh
# Start the gateway and each client in separate terminals.
rfrps -c rfrps.toml
rfrpc -c office.toml
rfrpc -c home.toml

# After both clients connect, check each account and its allowed port.
rfrps users
rfrpc -c office.toml st -n web
rfrpc info --config=home.toml -j
curl -fsS http://127.0.0.1:6000/
curl -fsS http://127.0.0.1:7000/
```

分机部署时，修改网关 `listen` 和两个客户端的 `server`。CA 私钥离线保管，网关私钥只留在网关，office 私钥只留在 office 客户端。`home.token` 仅分发给网关和 home 客户端。两个客户端都需要网关 CA。跨设备传输证书签名请求时，参阅[设备授权注意事项](#设备授权)。

**账户证书续期**　保持账户名和端口不变，客户端开启 `auto_renew_device = true` 并指定 `tls.ca_file`。签发端执行 `rfrps id renew-device`，通过 `--grant issued/grant.toml` 指定授权文件。用生成的 `renewal.toml` 替换网关上的账户条目并[重载用户](#隧道账户)。客户端使用新证书重连后，将交付条目替换为新的 `grant.toml` 并再次重载用户。

### 原生 OIDC 和外部凭据命令

使用[网关](examples/oidc/rfrps.toml)和[客户端](examples/oidc/rfrpc.toml)模板前，请准备可用的 HTTPS 身份服务。将 `gateway.example.net`、`id.example.net`、证书路径和令牌声明值改成实际配置。示例只在网关回环地址监听业务端口。没有身份服务的部署可直接使用 Connection Key。

1. 为网关准备证书，两端设置 `tls.mode = "file"`。客户端用 `tls.ca_file` 或 `tls.use_system_ca` 验证网关。OIDC 要求 TLS 1.3，TCP、WS、WSS 和 QUIC 都自动使用复用。显式关闭加密或设置 `multiplex = false` 会报错。
2. 网关的 `auth.oidc.issuer` 填 HTTPS 签发者地址，`audience` 填期望的受众。服务发现和公钥下载均使用 HTTPS。在 `[auth.users.studio]` 设置 `method = "oidc"` 并将 `subject` 设为签名主体 `sub`。客户端填写 `auth.name = "studio"`。
3. 客户端从下表选择一种令牌来源。文件相对路径以配置目录为准。仅允许可信用户修改凭据文件和可执行程序。
4. 使用 `rfrps verify -c rfrps.toml` 和 `rfrpc verify -c rfrpc.toml` 离线检查配置和本地文件。网关在登录时验证签名和声明。用 `-c` 分别启动后，执行 `rfrpc info -c rfrpc.toml -j` 查看在线令牌到期时间 `oidc_expires_at`（Unix 秒）、续期成功次数 `oidc_refreshes` 和失败次数 `oidc_refresh_failures`。 若客户端 8080 端口提供 HTTP 服务，在网关运行 `curl -fsS http://127.0.0.1:6000/` 检查映射。

| 客户端 `[auth.oidc]` 字段 | 使用说明 |
|---|---|
| `token_file` | 登录和续期时读取文件中的单行 JWT 访问令牌。更新时原子替换文件。 |
| `token_command` | 每次需要令牌时执行经显式授权的命令。使用下方参数数组格式，命令应输出访问令牌。 |
| `token_endpoint`、`client_id`、`client_secret_file` | 通过 HTTPS 和 HTTP Basic 发起 OAuth 客户端凭据授权。此处的 OAuth 客户端 ID 与顶层的 rfrp ID 相互独立。续期时重新读取密钥文件。可选的 `scope` 和 `audience` 会发给令牌端点。 |

网关和使用 `token_endpoint` 的客户端可设置 `auth.oidc.ca_file`，用指定的 PEM 证书包替代系统根证书来验证身份服务。该配置与验证网关用的 `tls.ca_file` 相互独立。HTTPS 地址中不能包含用户凭据、查询参数或片段。

请让签发方提供 `typ` 为 `at+jwt` 或 `application/at+jwt` 的签名访问令牌。ID 令牌和不透明令牌无法使用。网关检查签名、签发者、受众、主体、整数到期时间和可选的 `nbf`。令牌上限为 12 KiB。客户端在到期前续期，只有同一身份且到期时间更晚的令牌才能延长会话。续期失败时保留原到期时间，到期后网关关闭连接并释放映射。当前不在线查询令牌撤销状态。

**外部凭据命令** 需要在配置命令的进程上显式添加 `--allow-unsafe=TokenSourceExec`，执行 `verify` 时也要带上这个参数。离线检查和服务热更新均不会执行命令。可执行文件使用绝对路径，参数逐个填写，程序不会自动调用 shell。命令须在 8 秒内向标准输出写入一个值，输出上限为 64 KiB。不要把密钥放进参数。嵌入式 SDK 默认禁止执行凭据命令。

```toml
[auth]
method = "token"
token_command = ["/usr/local/bin/rfrp-credential", "connection-key"]
```

使用共享密钥时，每个启用的凭据在启动时执行一次对应命令。修改命令需要重启。客户端在等待启动密钥期间收到关闭信号，会取消正在执行的命令。使用 OIDC 时，在 `[auth.oidc]` 下配置 `token_command = ["/usr/local/bin/rfrp-credential", "access-token"]`，不设置 `auth.token`、`auth.token_file`、`auth.token_env` 和 `auth.token_command`。

## 设备授权

将 [mTLS 网关](examples/mtls/rfrps.toml)和 [mTLS 客户端](examples/mtls/rfrpc.toml)配置复制到新建的私有目录。本机演示使用独立的 `[[grants]]` 授权，签发时省略 `--user`，配置中省略 `[auth]`。部署时请将 `edge.test` 换成实际的网关名称。

```sh
umask 077
# On the offline issuer
rfrps id init --server-name edge.test --out issuer
# On the client
rfrpc id req --name studio --out device
# Local lab only. Across hosts verify the CSR digest independently.
digest=$(openssl req -in device/agent.csr -outform DER | openssl dgst -sha256 -r | cut -d' ' -f1)
rfrps id issue --name studio --ca issuer --csr device/agent.csr \
  --csr-sha256 "$digest" --ports 6000 --out issued
cp issuer/gateway.pem issuer/gateway-key.pem issuer/ca.pem .
cp issued/agent.pem device/agent-key.pem .
# Append once, only to a fresh copy of the gateway example.
cat issued/grant.toml >> rfrps.toml
rfrpc id check -c rfrpc.toml --grant issued/grant.toml
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

在两个终端分别启动 `rfrps -c rfrps.toml` 和 `rfrpc -c rfrpc.toml`。若 8080 端口提供 HTTP 服务，用 `curl -fsS http://127.0.0.1:6000/` 检查转发。分机部署时，先调整监听和连接地址，按以下原则分发文件。

1. 只向签发端发送 `agent.csr`，通过独立的可信渠道确认 `id req` 打印的 64 位十六进制摘要，将核实过的摘要传给 `--csr-sha256`。`ca-key.pem` 离线保管，`agent-key.pem` 保留在设备上。
2. 将网关证书、私钥和 CA 放在网关配置旁。每条授权只追加一次。没有授权时设备无法接入。
3. 将 `issued/agent.pem` 和 `issued/ca.pem` 放在客户端私钥和配置旁，按上面的步骤检查授权并校验两端配置。

| `[[grants]]` 字段 | 填写规则 |
|---|---|
| `name` | 唯一、1–128 字节，无控制字符。身份工具要求 1–63 个 ASCII 字母、数字、点、连字符或下划线，首字符为字母或数字。 |
| `ports` | 必填整数数组，例如 `[6000, 6001]`，取值 1–65535。`[]` 不授予公开端口。 |
| `fingerprint` | 双向 TLS 设备叶证书的 SHA-256，64 位十六进制，不能重复授权同一指纹。直接使用签发结果。 |
| `previous_fingerprint` | 续签交付期间的旧设备证书指纹。 |
| `previous_der` | 签发工具生成的旧证书编码。 |
| `renewal_der` | 新证书编码。三个续签字段需与新指纹一起使用，或全部省略。 |
| `verifier_file` | 仅明文 SCRAM，使用此项时不填 `fingerprint`。 |

续签时请保留原始证书签名请求以及只包含该设备的授权文件。提前在客户端开启 `auto_renew_device = true`，确保证书目录可写。

```sh
# Run on the issuer with the original CSR, current leaf and single-device grant.
rfrps id renew-device --ca issuer --grant issued/grant.toml \
  --current issued/agent.pem --csr device/agent.csr --out next -j
```

默认只在证书剩余有效期不超过 30 天时续签。签发成功后，用 `next/renewal.toml` 替换旧授权并[重载授权表](#重载)。交付期间保持设备名和端口不变。设备使用新证书重连后，再用 `next/grant.toml` 替换临时条目并再次重载授权表。具名账户请按[账户证书续期](#token-与-mtls-混合示例)操作。

### 明文 SCRAM

**这种方式不会加密业务流量。** 仅在另有保护的网络中使用。运行 `rfrps id scram --name studio --ports 6000 --out credentials` 生成凭据。为明文 TCP 准备独立的配置，两端都省略 `[auth]`、`[tls]`、证书续期及 TLS 重载选项，在 `[transport]` 下设置 `encryption = "off"`。将生成的 `grant.toml` 追加到网关配置一次，把 `verifier.json` 放在配置旁。客户端省略 `client_id` 和 `server_name`，将 `password.txt` 放在配置旁并添加下表。

```toml
[scram]
# Match the gateway grant. Transfer only the generated password to the client.
username = "studio"
password_file = "password.txt"
```

`scram.username` 使用与 `client_id` 相同的字符规则。`scram.password_file` 存放 32–512 个非空格可打印 ASCII 字节，可带末尾换行。限制文件读取权限。每个凭据文件最大 4096 字节。生成的验证文件是 JSON，包含 `salt`（12–64 字节）、`iterations`（4096–262144）、`stored_key` 和 `server_key`（各 32 字节）。二进制字段以 Base64 编码。

## 管理页面与凭据

仅仪表盘和运维监控在前台每 5 秒刷新。其他页面按需刷新。连接关闭后，详情保留最近 1,024 条、最长 15 分钟。端口流量按协议和端口号汇总当前和已结束的连接，包含同号端口再次使用时的流量，重启网关后清零。没有独立入口端口的映射和不经过网关的直连流量不计入。

控制台打开后，网关向 GitHub 查询本项目发布列表，按主版本比较稳定版。绿色表示已是最新版，黄色表示有更新，灰色表示无法确认。点击版本查看对应发布。正常结果缓存 6 小时，失败缓存 15 分钟。

自动初始化在 [127.0.0.1:7500](http://127.0.0.1:7500/) 创建管理页，生成 `admin` 密码并保存加盐哈希。仅首次初始化时可用 `rfrps --no-web` 跳过。手写网关配置省略 `[web]` 就不会启动管理页。若需本机管理页，添加以下表并**替换密码**。

```toml
[web]
enabled = true
listen = "127.0.0.1:7500"
user = "admin"
password = "REPLACE_WITH_A_UNIQUE_DASHBOARD_PASSWORD"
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
| `web.user` | 空 | 控制台用户名，不能包含冒号。使用 `[auth]` 时必须提供用户名和密码或密码哈希。 |
| `web.password` | 空 | 控制台明文密码。保护配置文件，与 `password_hash` 互斥。 |
| `web.password_hash` | 未设置 | 带盐 Argon2id v19，内存 19456–65536 KiB、迭代 2–6、并行度 1–4。不能同时配置 `web.viewer`。 |
| `web.viewer.user`、`web.viewer.password` | 无只读账号 | 两项必填。先配置 `web.user` 和 `web.password`，只读账号的用户名和密码都要与之不同。 |
| `web.session_minutes` | `720` | 从登录开始计时，范围 1–10080 分钟。自动刷新不续期，重启使全部会话失效。 |
| `web.cert_file`、`web.key_file` | 未设置 | 同时给出两个 PEM 路径启用管理 HTTPS，和隧道证书分开。 |

打开 `/` 或 `/console/`。连接密钥与管理密码分开。记住用户名仅保存名称。同一来源一分钟内连续登录失败 8 次后，请等待一分钟再试。反向代理应保留原始 Host、协议和 Origin。

对于带 `password_hash` 的自动生成 TOML，运行 `rfrps admin reset -c rfrps.toml` 并重启网关。非交互初始化和重置分别把凭据写入 `.rfrps-bootstrap` 和 `.rfrps-admin-reset`。请私下领取并移除临时副本。使用 `web.password` 时直接修改受保护的配置文件并重启。

## Prometheus 指标

原生 `rfrps` 可单独提供只读 HTTP 采集入口。无需启用仪表盘。在 `rfrps.toml` 中添加下表，执行 `rfrps verify -c rfrps.toml`，然后重启网关。

```toml
[metrics]
enabled = true
# Use a free loopback port. Prometheus itself often listens on 9090.
listen = "127.0.0.1:9091"
```

| 字段 | 默认值 | 说明 |
|---|---|---|
| `metrics.enabled` | `false` | 仅设为 `true` 时启动监听。嵌入式网关由宿主负责采集。 |
| `metrics.listen` | `"127.0.0.1:9090"` | 回环 IP 和非零端口，也可用 `"[::1]:9091"` 等 IPv6 地址。启用时保留该端口。修改监听设置后需重启。 |

用 `rfrps info -j` 核对 `data.config.metricsListen`，在网关所在的网络命名空间运行 `curl -fsS http://127.0.0.1:9091/metrics`。该入口允许匿名 GET 和 HEAD 请求访问 `/metrics`，并提供空响应的 `/healthz`。不开放管理页和性能剖析接口。同一网络命名空间中的其他进程也可以读取指标。

在同一网络命名空间的 Prometheus 中添加采集任务。

```yaml
scrape_configs:
  - job_name: rfrps
    static_configs:
      - targets: ["127.0.0.1:9091"]
```

使用 Docker Compose 时，假设网关服务名为 `gateway`，可以为可信采集器设置 `network_mode: "service:gateway"`。仅加入同一个桥接网络无法共享回环地址。无需发布指标端口。使用宿主机网络时，回环地址属于宿主机。远程监控建议由本地采集器转发样本。

`rfrp_native_sessions` 和 `rfrp_native_pending_work_requests` 分别表示当前会话数与等待分配的工作请求数。`rfrp_native_mappings` 和 `rfrp_native_connections` 按固定的 `type` 标签分组。`rfrp_native_payload_bytes_total` 和 `rfrp_native_framed_bytes_total` 按 `direction`（`to_client` 或 `from_client`）统计正常完成的原生传输，与 `rfrps status -j` 中的 `native_traffic` 一致。网关无法统计点对点直连的业务数据。重启后进程计数重新开始。标签不含账户名、客户端 ID、映射名称、地址和端口。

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

客户端必须在**启动时**开启相应开关。修改原配置，先校验，再预览，最后用返回的编号应用。本机命令需使用运行服务的同一用户。预览失效时重新核对。 [客户端排空](usage_zh.md#排空与停止客户端)期间禁止新的重载和 Store 写入。执行 `rfrpc info -c rfrpc.toml -j` 查看 `phase` 和 `drain_streams`。若登录失败，查看 `last_failure.code` 和 `last_failure.hint`。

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
| 客户端 PTCP/PUDP 访问入口 | 额外开启 `dynamic_services`，在线[预览和应用](#重载私有访问入口)。 |
| 网关共享路由 | `rfrps reload routes --dry-run -j`。可更换已有监听上的规则。增加监听端口、删除端口的最后一条规则、切换监听协议或 TLS 终止方式均需重启。详见[在线更新共享路由](#在线更新共享路由)。 |
| 网关私有规则 | `rfrps reload priv --dry-run -j`。详见[重载网关私有规则](#重载网关私有规则)。 |
| 客户端预热数或后端设置 | 分别额外开启 `dynamic_pool` 或 `dynamic_backends`。改变后端策略可能关闭在途连接。 |
| 全局授权与具名账户，包括 `auth.allow_ports` 和 `auth.users.NAME.allow_ports` | `rfrps reload users --dry-run -j`。详见[隧道账户](#隧道账户)。 |
| 双向 TLS 或 SCRAM 设备授权 | `rfrps reload grants --dry-run -j`。移除设备或变更凭据将断开该设备。 |
| 网关 `transport.pool_count` | `rfrps reload pool --dry-run -j`。调整上限时，每个仍可接收任务的客户端都需已开启 `dynamic_pool_limit`。已撤下入口并进入排空的客户端不参与。 |
| 网关 HTTPS 和加密 TCPMUX 证书 | `rfrps reload vhost --dry-run -j`。详见[在线更换站点证书](#在线更换站点证书)。 |
| 网关隧道 TLS 证书、私钥与 CA | `rfrps reload tls --dry-run -j`。移除受信任的客户端 CA 会断开所有 mTLS 会话。使用 `--reconnect` 会断开所有客户端。 |
| 需重启网关的设置 | 如 `listen`、`proxy_bind`、`direct_ports`、`port_limits`、`web`、`metrics`、`ssh`、OIDC 签发方。 |
| 需重启客户端的设置 | 如 `server`、`server_name`、`client_id`、`auth`、`store_file`、`transport.dns_server`、`transport.proxy_from_env`、`transport.proxy`、VNET、`local_reload` 和 `dynamic_*` 开关。 |
| 需重启对应进程的设置 | 如 `log`、隧道 TLS 文件路径、`transport.protocol`、`transport.encryption`、`transport.multiplex` 及 `transport.udp`。 |

网关每次只应用一类改动。例如，调整 `auth.allow_ports` 时先单独保存授权修改，再执行 `rfrps reload users --dry-run`。如果同时改了 `listen`，网关会拒绝本次重载。下面是示例输出，行列取决于实际文件。

```text
Configuration reload rejected
  Field       main configuration at line 2, column 13 [listen]
  Reason      This setting is read at startup
  Action      Restore its running value or restart rfrps to apply the change.
The running configuration remains unchanged.
```

还原 `listen` 后可重新预览授权。若需切换监听地址，请安排重启。`reload tls` 和 `reload vhost` 读取当前配置路径上的文件内容。更换证书路径时请重启网关。

在网关将 `--dry-run` 换成 `--if-preview ID`，编号取自 `data.previewId`。用 `rfrps info -j` 和 `rfrps proxies` 核对结果。超时可能发生在修改生效之后，重试或恢复备份前先检查运行状态。

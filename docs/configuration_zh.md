# rfrp 原生模式配置参考

[中文首页](../README_zh.md) · [English](configuration.md) · [安装与命令行](usage_zh.md) · [Docker](docker_zh.md) · [frp 兼容模式](frp_zh.md)

在网关上编辑 **`rfrps.toml`**，在运行内网服务的主机上编辑 **`rfrpc.toml`**。第一次使用可直接[运行本机示例](#运行示例)。要连接官方 frp，请改用 [frp 兼容配置](frp_zh.md)。

**先核对版本。** 本页适用于 v0.3.0。使用 [v0.2.0 发行包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.2.0)时，请查阅 [v0.2.0 配置参考](https://github.com/HuChengSheng/rfrp/blob/v0.2.0/docs/configuration_zh.md)。原生模式请使用同一版本的网关和客户端。[升级与回退](usage_zh.md#升级与回退)前先备份配置。

| 想做什么 | 去哪里配置 |
|---|---|
| 建立连接 | [分机部署](#将示例改为两台主机) · [网关监听](#网关) · [客户端地址](#客户端) · [连接密钥与 TLS](#连接密钥与-tls) |
| 给不同客户端分配权限 | [隧道账户](#隧道账户) · [Token 与 mTLS](#token-与-mtls-混合示例) · [OIDC](#原生-oidc-和外部凭据命令) · [设备授权](#设备授权) |
| 发布或访问服务 | [端口映射](#端口映射) · [UDP](#udp-端口映射) · [私有服务](#私有-tcp-和-udp) · [虚拟网络](#虚拟网络) · [SSH](#ssh-反向转发) |
| 按域名或路径分流 | [HTTP 与 HTTPS](#共享-http-和-https-端口) · [TCPMUX](#共享-tcp-入口) · [内置后端](#内置后端) |
| 分配流量或限制带宽 | [负载均衡与健康检查](#负载均衡与健康检查) · [限速](#带宽限制) |
| 调整隧道 | [传输](#传输) · [预热连接](#工作连接) · [多路复用](#tcp-多路复用) · [出站代理](#出站代理) · [QUIC](#quic) · [压缩](#压缩) |
| 修改和保存配置 | [分片与环境变量](#分片配置与环境变量) · [持久化动态映射](#持久化动态映射) · [重载或重启](#重载) |
| 监控与排障 | [管理页面](#管理页面与凭据) · [Prometheus](#prometheus-指标) · [日志](#日志) · [常见问题](usage_zh.md#常见问题) |

## 运行示例

自动生成配置请看[快速开始](../README_zh.md#快速开始)。想同时试用 TCP 和 UDP，可运行[自带后端的本机演示](examples/README_zh.md#运行本机演示)。以下手动 TCP 示例只监听回环地址，假设每个终端都能通过 `PATH` 找到 `rfrps` 和 `rfrpc`。

已有源码时，把 [rfrps.toml](examples/rfrps.toml) 和 [rfrpc.toml](examples/rfrpc.toml) 复制到新建的私有目录，然后进入该目录。使用 v0.3.0 发行包时，可直接在终端执行以下命令。

```sh
mkdir -m 700 rfrp-local && cd rfrp-local
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.0/docs/examples
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"
```

在该目录中生成一次密钥并校验两份配置。

```sh
# Exclusive creation protects an existing key.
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

### 将示例改为两台主机

假设网关地址为 `192.168.1.3`，内网应用与 `rfrpc` 在同一台机器上，监听 TCP 8080。将同一份 `connection.key` 安全地放在两端的配置文件旁，然后修改示例里的以下字段。

| 文件 | 配置位置 | 示例值 | 作用 |
|---|---|---|---|
| `rfrps.toml` | 顶层 | `listen = "0.0.0.0:7443"` | 允许客户端从其他主机连接网关。 |
| `rfrps.toml` | 顶层 | `proxy_bind = "192.168.1.3"` | 让访问者通过网关的这个本机地址访问服务。 |
| `rfrps.toml` | `[auth]` | `allow_ports = ["6000"]` | 只允许客户端申请网关的 6000 端口。 |
| `rfrpc.toml` | 顶层 | `server = "192.168.1.3:7443"` | 填写客户端能访问的网关地址。 |
| `rfrpc.toml` | `[[services]]` | `listen = ":6000"` | 访问者连接的网关端口。也可改用 `port = 6000`，两者选一。 |
| `rfrpc.toml` | `[[services]]` | `target = "127.0.0.1:8080"` | 内网应用的地址。应用在其他机器上时，改用客户端可达的地址。 |

请替换示例 IP，并在网关防火墙中允许客户端访问 TCP 7443、允许指定访问者访问 TCP 6000。先启动网关，再启动客户端。从访问者主机执行 `curl http://192.168.1.3:6000/` 检查转发。连接密钥用于客户端登录，请为应用另设访问控制。

## 配置文件选择

用 `-c 文件` 或 `--config 文件` 指定配置路径。省略时，程序在当前目录查找与程序同名的 `.toml`、`.yaml`、`.yml` 或 `.json` 文件。存在多份配置时必须指定路径。请使用运行账户或 root 拥有的私有目录。

| 操作 | 网关 | 客户端 |
|---|---|---|
| 检查配置 | `rfrps verify -c rfrps.toml` | `rfrpc verify -c rfrpc.toml` |
| 启动 | `rfrps -c rfrps.toml` | `rfrpc -c rfrpc.toml` |
| 查看状态 | `rfrps status` | `rfrpc st -c rfrpc.toml` |

- 没有配置时，网关首次运行生成 `rfrps.toml`。客户端执行 `rfrpc -s HOST -m 6000:8080`，注册成功后生成 `rfrpc.toml`。快捷覆盖和保存使用 TOML。原生配置使用 UTF-8，最大 4 MiB，拒绝未知字段。
- 顶层字段必须放在第一个表头之前。表格中的 `auth.method` 指 `[auth]` 下的 `method`。每个 `[[services]]` 都开始一条新映射。凭据、证书和静态目录的相对路径从配置文件所在目录解析。日志路径从进程工作目录解析。

| 两端顶层字段 | 默认值 | 说明 |
|---|---|---|
| `schema_version` | `1` | 整数。当前原生配置仅支持版本 1。 |
| `mode` | `"native"` | `"frp"` 用于包含 `[compat]` 的[启动文件](frp_zh.md)。直接读取官方格式时用 `--mode frp`。 |
| `includes` | `[]` | 按顺序追加的分片文件名列表，放在首个表头之前。 |

## 分片配置与环境变量

在主文件顶部用 `includes` 列出分片文件。把常改的映射和路由放入分片，认证、传输、网关监听和重载选项留在主文件。主文件与分片中的条目一起生效，请避免名称或端口冲突。分片能授予设备访问权限，请限制写入权限。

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

编辑分片后，按主文件路径校验和[重载](#重载)。用 `rfrpc reload -c client.toml --dry-run` 预览客户端修改。网关修改设备授权时用 `rfrps reload grants --dry-run`，修改共享路由时用 `rfrps reload routes --dry-run`。校验失败时原配置继续生效。

| 错误位置 | 去哪里检查 |
|---|---|
| `includes[0] at line 11, column 6 [services[1].port]` | 第一个分片的第 11 行第 6 列，检查第二条服务的 `port`。 |
| `Store services[0].port` | 用 `rfrpc store ls` 检查第一条持久化映射是否与配置文件端口冲突。 |
| 缺少字段或连续端口范围无效 | 检查提示所在的配置段和 `count` 原始设置。 |

[备份配置](usage_zh.md#linux-离线备份)时，请一并保存主文件、全部分片与所需凭据，保留相对路径结构。在新主机上还需恢复目录外的文件和环境变量。

## 网关

[rfrps.toml](examples/rfrps.toml) · [设备证书示例](examples/mtls/rfrps.toml)

| 顶层字段 | 默认值 | 示例与作用 |
|---|---|---|
| `listen` | `"0.0.0.0:7443"` | 客户端连接网关的地址。填写网关本机 IP 和端口，例如 `"[::]:7443"`。默认放通 TCP，使用 QUIC 时放通 UDP。 |
| `direct_ports` | 未设置 | 启用 PTCP 或 VNET 直连时，填写网关上两个不同的 UDP 端口，例如 `[7444, 7445]`。 |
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

网关支持标准 OpenSSH 反向 TCP 转发，内网主机无需安装 `rfrpc`。省略 `[ssh]` 即不开启 SSH 监听。SSH 连接使用自身的加密和公钥认证，原有 `rfrpc` 会话仍沿用自身的 TLS 和认证设置。禁止 Shell、远程执行、SFTP、本地正向转发和密码登录。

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

**SSH 提供端仅支持中转。** 访问端将 `path` 设为 `"relay"` 或保留默认的 `"auto"`。`rfrpc info` 显示 `ssh_relay_only` 属于正常情况。`"direct"` 无法用于 SSH 提供端。需要[私有 TCP 直连](#可选的私有-tcp-直连)时，请在提供端运行 `rfrpc`。需要端到端保密时，请在应用中启用加密。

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

修改 SSH 配置或密钥文件后重启 `rfrps`。用 `rfrps ssh` 核对运行中的主机指纹，和 `ssh-keygen -lf gateway_ssh_key.pub` 的输出比较。使用 `rfrps ts -T ssh`、`rfrps proxy -u studio`、`rfrps conn -p 6000`、`rfrps ev -T ssh` 查询会话、映射、活动连接和事件。控制台支持按传输协议和用户筛选，密钥指纹仅供本地管理查询。兼容模式的 `v0@` 命令和公钥限制见 [SSH 网关](frp-examples_zh.md#ssh-网关)。

## 客户端

[rfrpc.toml](examples/rfrpc.toml) · [设备证书示例](examples/mtls/rfrpc.toml)

| 顶层字段 | 默认值 | 示例与作用 |
|---|---|---|
| `server` | 必填 | 网关地址，例如 `"edge.example.net:7443"` 或 `"[::1]:7443"`。只有 `-s` 快捷参数会补全省略的端口。 |
| `client_id` | 自动生成 | 用来在控制台和命令行中识别客户端。要固定名称，填写 1–64 个 ASCII 字母、数字、点、下划线或连字符。快捷启动会保存名称，手写配置省略时每次启动会重新生成。选择登录账户请用 `auth.name`。独立设备授权时省略此项。 |
| `server_name` | `server` 中的主机名或 IP | 自备证书的名称与连接地址不同时，填写证书上的名称。使用自动证书或明文模式时省略。 |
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

每个客户端最多配置 64 条服务和 64 条访问入口，主文件、分片和 Store 合并计数。若 `rfrpc verify -c rfrpc.toml` 提示注册信息超过 64 KiB，请缩短两端引用的服务名或提供端标识，或把映射分给多个客户端。仅拆分文件无法解决这个问题。

## 持久化动态映射

在 `rfrpc.toml` 首个表头前设置以下顶层字段。[客户端示例](examples/rfrpc.toml)已开启 `local_reload` 和 `dynamic_services`，只需取消 `store_file` 的注释，避免重复定义。首次启用 Store 或更改路径后重启客户端。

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
- Store 中的映射不能覆盖主文件或分片中的条目。若同时改过配置文件，请先执行 `rfrpc reload`。用 `rfrpc store` 管理条目，备份时另存 Store 文件。直接编辑 Store 后，需核对文件并重启客户端才能继续写入。
- 首次保存时自动创建 Store。请确保运行账户能读写所在目录。目录只读时，已有的有效映射仍可用，无法保存更改。文件损坏或无法读取时客户端启动失败。保存失败后若客户端重新连接，请用 `rfrpc store ls` 和 `rfrpc st` 核对结果再重试。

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
| `services.multiplex` | 继承 `transport.multiplex` | 只改这条服务。`true` 启用复用，`false` 使用独立连接。v0.2.0 请省略。见 [TCP 多路复用](#tcp-多路复用)。 |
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

先在网关授权 6000–6002。上例的对应关系如下。

| 映射名称 | 网关端口 | 客户端目标 |
|---|---|---|
| `worker-6000` | `6000` | `127.0.0.1:8000` |
| `worker-6001` | `6001` | `127.0.0.1:8001` |
| `worker-6002` | `6002` | `127.0.0.1:8002` |

- `count` 可用于 TCP 或 UDP。指定固定非零入口端口和 `主机:端口` 目标。两个范围的末端都不能超过 65535。
- 显式填写 `count = 1` 也会添加端口后缀。需要保留原名时省略 `count`。含后缀的名称最多 128 字节。
- 每条映射单独限速。需要在线调整数量时，启动前开启 `local_reload` 和 `dynamic_services`。

### 自动分配端口

使用 Token 时，在 `rfrps.toml` 已有的 `[auth]` 表中限制分配范围，例如 `allow_ports = ["6000-6010"]`，修改后用 `rfrps reload users` 生效。使用独立 mTLS 授权或 SCRAM 时，网关从设备获准使用的端口中选择。使用 Docker 时，按所需协议发布相同范围的端口，例如 `-p 6000-6010:6000-6010/tcp -p 6000-6010:6000-6010/udp`，另行检查宿主机防火墙规则。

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

固定端口优先。自动分配会避开控制、管理和共享入口使用的端口。若有服务分配失败，整批注册会失败。重载失败时原有映射仍然有效。预览不会占用端口。

重连后可能分到不同的端口，请重新运行 `rfrpc st` 确认。需要稳定地址时请指定固定端口。启用 `dynamic_ports = true` 后，撤销端口授权会断开相关连接并暂停映射，恢复授权后可以重新启用。

### UDP 端口映射

UDP 服务使用 `type = "udp"`。默认隧道仍使用 TCP 7443，改用 [QUIC](#quic) 时放通 UDP 7443。还要单独放通示例中的 UDP 6000。支持空包，单包最多 65,507 字节。每条映射最多 128 条关联，同一客户端的并发转发上限为 128。关联空闲 30 秒后过期。

网关有多个 IP 时，v0.3.0 之后的版本会使用收到请求的本地单播 IP 回复。希望同时在多个地址上提供服务时，`proxy_bind` 可保留通配地址。同一访问端用相同的源 IP 和端口访问两个网关 IP 会建立两条关联，各占一个 `max_sources` 名额。

如果 rfrps 提示无法获取 UDP 数据包地址信息，或仍在使用 v0.3.0，请为映射指定具体的 `proxy_bind`，为 PTCP 和 VNET 直连探测指定具体的 `listen` 地址和端口。这会缩小监听范围。在 Docker 中应使用容器内可用的 IP。如果地址转换将多个公网 IP 映射到同一容器 IP，网关只能看到这个容器 IP。

```toml
# Add to rfrpc.toml. Allow port 6000 on the gateway and publish 6000/udp in Docker.
[[services]]
name = "udp-demo"
type = "udp"
port = 6000
target = "192.168.1.50:5000"
```

#### 限制 UDP 队列

公网 UDP 在 `rfrps.toml` 配置，私有 PUDP 在访问端的 `rfrpc.toml` 配置。限制只作用于本地入口收到的请求。各端独立配置，改动后重启对应进程。

```toml
# Per UDP association. These two values are the defaults.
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

| 字段 | 默认值 | 用途与范围 |
|---|---|---|
| `source_packets` | `16` | 每个来源最多可等待转发的包数，1–1,024。 |
| `source_bytes` | `131072` | 每个来源可等待转发的总字节数，1–16,777,216。 |
| `max_sources` | 未设置 | 同时允许的来源数，1–128。 |
| `max_queued_packets` | 未设置 | 所有来源合计等待转发的包数，1–131,072。 |
| `max_queued_bytes` | 未设置 | 所有来源合计等待转发的字节数，1–1,073,741,824。 |

三个 `max_` 选项可写在 `[transport.udp.mapping]`（每条映射）或 `[transport.udp.session]`（整个客户端）下。省略时不额外限制。达到任一上限后，新包会被丢弃。空包占一个包名额。运行 `rfrps udp -j` 查看 `udp.dropped_packets`，再用 `udp.mapping`、`udp.session` 和 `udp.drops` 定位限制来源。

#### 按来源查看 UDP 后端

仅在使用双向 TLS 设备授权且允许网关查看内网地址时启用。两项默认都关闭。

1. 在 `rfrps.toml` 顶部设置 `accept_backend_reports = true`。
2. 在 `rfrpc.toml` 对应的 `[[services]]` 中设置 `report_backend = true`。
3. 运行 `rfrps conn -t udp -b` 查看各来源的目标，或用 `rfrps proxy -t udp -b` 查看每条映射的最近报告。

`connected` 表示已选定目标地址，无法证明数据送达。重载后新来源使用新目标，已有来源继续使用旧目标。

## 私有 TCP 和 UDP

想让指定设备访问内网服务，又不想在网关开放业务端口时，使用私有 TCP（`ptcp`）或私有 UDP（`pudp`）。在提供端和访问端分别运行 `rfrpc`。访问者只需连接本机的 `bind` 地址。提供端只有 OpenSSH 时，请看 [SSH 私有访问](#ssh-共享入口与私有访问)。

中转时，两端到网关默认使用 TLS 1.3。若要求网关也无法读取内容，请让应用使用 HTTPS 或 SSH。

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

中转时，提供端和访问端可分别设置[压缩](#压缩)，两端无需一致。PTCP 直连时使用访问端的设置。PUDP 只支持中转。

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

- `private` 可简写为 `priv`。用 `--dry-run` 查看变更。预览最多显示 64 条，若 `changesTruncated` 为真，请核对完整配置。
- `affectedConnections` 为当前受影响的连接估计数，包括正在等待提供端回复的请求。实际断开数量可能不同。
- 用 `--if-preview` 应用已核对的变更。若预览过期或混入其他配置修改，请修正后重新预览。超时时先用 `rfrps info -j` 查看 `data.config.privateRevision` 和 `privateRules`。撤权可能已生效。
- 移除某台设备的授权会终止它到该服务的中转、直连及 UDP 会话。删除整条规则会阻止所有访问和该服务的新注册，已在线的提供端可以保留注册。恢复规则后，仍在线的两端可以再次发起连接。设备重连时，网关会重新检查它申报的全部访问目标。
- PTCP 和 PUDP 可用 `allow = []` 暂停授权，保留服务定义和提供端注册资格。SSH 命名服务需保留与编号匹配的规则。VNET 规则仍要求恰好一个对端，要暂停链路可移除该规则。修改客户端虚拟网卡参数需重启。
- 关闭 `direct` 会终止直连及其协商，已在中转的连接继续传输。新请求按访问端的 `path` 选择路径。`direct_ports` 必须在启动时配置。即使关闭最后一条直连规则，观测端口也保持监听。要关闭端口，删除 `direct_ports` 后重启网关。

### 重载私有访问入口

在访问端的主配置顶部启用 `local_reload = true` 和 `dynamic_services = true`，再启动 `rfrpc`。保持客户端在线，修改 `[[access]]` 或其所在分片。例如，将示例中 `web` 的 `bind` 改为 `"127.0.0.1:16001"`，保留 `echo` 的 UDP 端口 16000。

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

每个请求都经过网关授权。私有 TCP（`ptcp`）默认使用 `path = "auto"`，私有 UDP（`pudp`）当前只支持中转。选路策略写在访问端对应的 `[[access]]` 中。

| PTCP 策略 | 新连接的选路顺序 | 无法直连时 |
|---|---|---|
| `auto`（默认） | 优先局域网直连，再尝试外部 UDP 映射直连 | 通过网关中转 |
| `direct` | 优先局域网直连，再尝试外部 UDP 映射直连 | 关闭请求，禁止中转 |
| `relay` | 只走网关中转 | 跳过所有直连探测 |

以 `web` 服务为例，保留原有账户和授权，按下表设置直连。

| 文件 | 配置位置 | 设置 |
|---|---|---|
| [gateway.toml](examples/private/gateway.toml) | 首个表头之前 | `direct_ports = [7444, 7445]` |
| 同一网关文件 | 对应的 `[[private_services]]` | `direct = true` |
| [provider.toml](examples/private/provider.toml) | 对应的 `[[services]]` | `direct = true` |
| [access.toml](examples/private/access.toml) | 对应的 `[[access]]` | 保留默认的 `path = "auto"`，或按上表选择。 |

重启网关和提供端。在网关上放通两个不同的 UDP 端口，范围 1024–65535，避开控制和管理端口。Docker 部署时保持内外端口一致，例如 `-p 7444:7444/udp -p 7445:7445/udp`。无需另配 STUN 服务。

直连要求 TLS 1.3。使用出站代理或关闭 TLS 时，请关闭提供端直连，访问端选 `"relay"` 或 `"auto"`。如需限制使用的网卡，请指定 `transport.source_ip`。不希望向对端透露本地或公网地址时，选 `"relay"`。

`auto` 直连失败后会中转，同一入口在接下来的 5 秒内直接中转。已建立的连接若中断，需要由应用重新连接。

**升级提示**　网关、提供端和访问端请使用同一版本。指定 `relay` 可以跳过直连探测，仍然要求各端原生协议兼容。

在访问端执行 `rfrpc info -c access.toml -j`，查看 `access[].routing`。`last_path` 的值为 `lan`（局域网直连）、`direct`（公网直连）、`relay`（中转）或 `refused`（拒绝）。网关只统计中转流量，直连流量请在提供端查看。

| `last_failure` | 建议检查 |
|---|---|
| `disabled` | 确认网关规则和提供端服务均已启用 `direct`。 |
| `mapping_changed`、`discovery` | 确认两个 UDP 端口都已开放且内外端口一致。网络无法稳定直连时使用 `auto` 或 `relay`。 |
| `address_family` | 检查双方能否使用相同的 IP 版本连接网关。 |
| `handshake` | 检查对端网络和防火墙是否允许 UDP 通信。 |
| `cooldown` | 等待 5 秒，再发起一次新请求。 |

## 虚拟网络

使用 `type = "vnet"` 可以让两台已授权的客户端通过虚拟 IP 双向通信，网关不开放公网业务端口。对端可以访问虚拟接口上的服务，包括监听所有地址的服务。请配置主机防火墙并保留应用层认证。只需访问单个服务时优先使用 PTCP 或 PUDP。

Linux 客户端需要 TUN 设备及网络管理权限。Docker 启动客户端时添加 `--device /dev/net/tun --cap-add NET_ADMIN`，并确保容器内的运行账户有权使用它们。网关无需这些权限。macOS 尚未验证，其他客户端平台暂不支持。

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

升级两端客户端后，VNET 直连会自动分开传输 TCP 和 UDP，减少大文件下载时小型 UDP 报文的等待。无需新增端口或配置。若一端只支持单流，双方会自动使用单流。中转连接的使用方式不变。

客户端的 `vnet` 状态显示当前会话的 IP 收发字节数、丢包数和在线对端。地址不匹配时链路不会上线，请核对两端配置。修改虚拟地址和对端需要重启客户端。客户端停止或失去网关会话时会回收虚拟网卡和对应路由。

## 共享 HTTP 和 HTTPS 端口

下面的示例将网关上的 HTTP 请求转到客户端的 8080 端口。**`rfrps` 与 `rfrpc` 之间默认使用 TLS 1.3**。访问者到网关、客户端到此示例应用之间仍是明文 HTTP。需要保护这两段时，按下表配置 HTTPS。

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

HTTP 和网关解密的 HTTPS 会设置 `X-Forwarded-For`、`X-Forwarded-Host` 和 `X-Forwarded-Proto`。遇到 404，请核对域名和路径。遇到 503，请在管理页查看匹配路由的后端是否在线且健康。网关不会改用较短路径的规则。后端应在 60 秒内返回响应头，上传时间也计入此限制。

网关最多支持 64 个共享端口、1,024 条规则、合计 2,048 个成员绑定。客户端可通过 `dynamic_services` 增删映射。改变客户端解密位置需重启客户端。

### 在线更新共享路由

在原生网关上，修改原配置或分片里的 `[[routes]]`，用运行网关的系统用户执行 `rfrps reload routes`。也可用 `route` 或 `rt` 简写。使用本节的 HTTP 示例时，保留 `app.example.test` 的原规则，追加以下规则即可让同一服务同时接收第二个域名。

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
- 新的 HTTP 请求按新规则分配，即使访问者沿用已有连接。在途请求和已有 TCP、CONNECT、升级连接及 HTTPS 透传不受影响。修改密码不会断开已建立的连接。
- 新增 HTTPS 域名时，请确保证书覆盖该域名。已有站点的证书路径保持不变。在原路径更新证书内容后运行 `rfrps reload vhost`。修改站点列表后需重新预览换证操作。
- 更换后端时，先添加新成员，确认上线并通过健康检查后再删除旧成员。移除最后一条规则后，服务可能仍显示已注册，但不会再接收请求，重新登录前需恢复匹配的规则。

**预览与回滚**

`--dry-run` 最多列出 64 条变更，不显示认证凭据。若 `changesTruncated` 为真，请核对完整文件。配置无效或预览过期时，原规则继续生效。运行 `rfrps info -j` 核对 `data.config.routesRevision` 和 `sharedRoutes`。回滚时恢复原配置，重新预览并应用。

### 在线更换站点证书

支持在 `rfrps` 运行期间更换由网关解密的 HTTPS 和加密 TCPMUX 入口证书。使用启动网关的系统用户操作。先保留旧证书链和密钥的安全副本，把新 PEM 文件部署到当前站点的 `cert_file` 和 `key_file` 路径，再预览和应用。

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
- 证书文件中先放站点证书，再依次放中间证书。检查有效期、私钥是否匹配及域名是否受证书保护。同一域名和端口下的所有路径共用一份证书。请确保访问端信任签发机构。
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

| `balance` | 默认使用场景 | 如何选择 |
|---|---|---|
| `round_robin` | HTTP、由网关解密的 HTTPS | 按权重轮流分配请求，适合处理时间相近的请求。 |
| `least_conn` | TCP、HTTPS 透传、TCPMUX | 优先选择相对负载较低的后端，适合持续时间不同的连接。 |
| `ip_hash` | 需显式设置 | 尽量把同一来源 IP 的请求交给同一后端。用户共用 NAT 或上游代理时，流量可能集中。 |

`weight` 默认 `1`，可填 1–1000 的整数。例如，使用 `round_robin` 时，上例权重为 2 的 `studio` 通常会收到约两倍于 `studio-2` 的请求。每组最多 32 个成员。所有成员都不可用时，HTTP 返回 503，TCP 关闭新连接。

**设置健康检查**

- TCP 服务在 `[[routes]]` 下添加 `[routes.health]`，检查能否连接目标 TCP 端口或 Unix 套接字。没有拨号目标的内置服务请省略。
- HTTP 或由网关解密的 HTTPS 在 `[[routes]]` 中设置 `health_path = "/ready"`。确保该路径的 GET 请求返回 2xx。仅设置路径时，失败一次即暂停向该后端分配请求。需要调整阈值时，添加下表。`health_path` 和 `balance` 要写在 `[routes.health]` 前。

| `[routes.health]` 字段 | 默认值 | 说明 |
|---|---|---|
| `interval_secs` | `5` | 上次检查结束到下次检查开始的秒数，1–3600。 |
| `timeout_ms` | `3000` | 单次检查的超时时间，100–10000 毫秒。 |
| `failures` | `2` | 连续失败多少次后暂停分配请求，1–100。 |
| `successes` | `1` | 新上线或恢复中的后端连续成功多少次后接收请求，1–100。 |

- 用 `rfrps proxies -p 6000 -j` 查看 `routes` 中的策略、权重和健康状态。管理页的映射详情显示相同信息。现有监听上的健康策略可以[在线更新](#在线更新共享路由)。

### 从客户端查看路由健康状态

在客户端执行以下命令。普通 `rfrpc st` 和 `rfrpc info` 只读本机状态，增加 `-H` 或 `--health` 后，客户端会向当前网关查询该会话的路由健康结果。查询不会额外拨号到后端或发送 HTTP 探测。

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
- 原生 UDP 只支持 `"v2"`，每个数据报都携带来源和目的地址。含头超过 65,507 字节时整包丢弃。目的地址为收到请求的本地 IP 和端口。v0.3.0 或无法获取数据包地址信息时，使用绑定的监听地址，可能是通配地址。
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
- 按压缩前的业务流量限速，包含转发的 HTTP 头、健康检查和透传的 TLS 数据。隧道自身的加密与控制流量不计入。
- 流式传输会等待额度恢复。UDP 额度不足时整包丢弃，空数据报按 1 字节计。每秒额度至少应能容纳预期的最大数据报。
- `rfrpc info -j` 显示 `bandwidth_bytes_per_second` 和 UDP 的 `rate_limited_packets`。`rfrps info -j` 显示 `portLimitsBytesPerSecond`。`rfrps proxies -t udp -j` 的 `udp.rate_limited_packets` 是网关因限速丢弃的包数。修改已有上限需重启对应进程。仅重载目标地址不会重置服务额度。

## 内置后端

从下面选择**一个**示例替换客户端的 `[[services]]` 段。示例共用同一个网关端口，请保持网关入口仅监听回环地址。

### HTTP 桥接

在 `rfrpc.toml` 中配置 `[services.http]`，可以改写请求头、启用 HTTP/2 或让多个请求复用后端连接。

| 需要的效果 | 如何配置 |
|---|---|
| 将共享 HTTP 入口转到本机 8080 | 填写 `target = "127.0.0.1:8080"`，省略 `[services.http]`。 |
| 复用 HTTP 后端连接 | 填写 `target = "http://127.0.0.1:8080"` 并添加 `[services.http]`，没有其他选项时保留空表。 |
| 让后端收到指定域名 | 在 `[services.http]` 中填写 `host_header_rewrite`。 |
| 更换目标后让长连接上的新请求使用新后端 | 在文件顶部设置 `local_reload = true`，在 `[services.http]` 中设置 `target_per_request = true`。 |

在[分片示例](examples/split/client.toml)中，将 `includes` 里的 `rules/site.toml` 换成 [`rules/bridge.toml`](examples/split/rules/bridge.toml) 即可试用。网关无需修改。

如果后端按 TCP 连接识别用户，请使用独占 TCP 映射或 HTTPS 透传。`multiplex = false` 只控制隧道复用，不能保证后端连接独占。

```toml
[[services]]
name = "web"
listen = ":6000"
target = "http://127.0.0.1:8080"

[services.http]
# Optional HTTP settings for a dedicated port or a shared web route.
host_header_rewrite = "app.example.net"
# Requires local_reload = true at the top of rfrpc.toml.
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

上例将 `/docs/index.html` 对应到 `public/index.html`。请将密钥和配置文件放在网站目录之外。

| `[services.files]` 字段 | 默认值 | 用法 |
|---|---|---|
| `root` | 必填 | 指向已有的网站目录。相对路径以客户端主配置目录为准。 |
| `strip_prefix` | 空 | 访问路径中要去掉的前缀，例如 `"docs"`。首尾不加斜杠，不能包含 `.` 或 `..` 路径段。 |
| `list_directory` | `false` | 设为 `true` 允许查看目录列表。 |
| `user`、`password` | 均为空 | 开启 HTTP Basic 认证时两项一起填写。用户名不能包含冒号。 |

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

在 `[transport]` 下填写下表中的字段。例如，设置 `transport.protocol` 时，在表里写 `protocol = "tcp"`。只想转发 UDP 服务时，请配置 [UDP 映射](#udp-端口映射)，无需修改隧道协议。

| 配置项 | 默认值 | 配置位置与用法 |
|---|---|---|
| `transport.protocol` | `"tcp"` | 两端相同。可选 `"tcp"`、`"websocket"`（`"ws"`）、`"wss"` 或 [`"quic"`](#quic)。修改后重启两端。 |
| `transport.encryption` | `"required"` | 默认使用 TLS 1.3。仅使用 TCP 和[明文 SCRAM](#明文-scram)时可在两端设置 `"off"`。 |
| `transport.websocket_path` | `"/rfrp"` | 仅 WS 和 WSS。两端路径相同，以 `/` 开头，最长 512 个字符。仅允许 ASCII 字母、数字、斜杠和 `-._~`，禁止连续斜杠、单独的 `.` 或 `..` 路径段和查询参数。 |
| `transport.multiplex` | TCP、WS、WSS 客户端 `false`，TLS 网关 `true` | 客户端设为 `true` 启用[多路复用](#tcp-多路复用)。网关设为 `false` 禁止复用。QUIC 和 OIDC 必须复用。 |
| `transport.pool_count` | 网关 `4`，客户端 `"auto"` | 网关限制每个客户端的预热数量，客户端设置需要预留多少条。两端均可填 0–16 的整数。见[版本差异和示例](#工作连接)。 |
| `transport.compression` | `"auto"` | **仅客户端**。`"auto"`、`"on"` 或 `"off"`，可按服务覆盖。见[压缩](#压缩)。 |

### 工作连接

`transport.pool_count` 用来提前准备转发连接，减少新请求的等待时间。通常可以省略。预热不会提前访问内网应用。

| 文件 | 可用值 | 省略时 |
|---|---|---|
| `rfrps.toml` | 整数 `0`–`16`，限制每个客户端可预留的数量。 | 上限为 `4`。 |
| `rfrpc.toml`，v0.3.0 | `"auto"` 或整数 `0`–`16`。 | 使用 `"auto"`，按需增减。全部服务复用时默认按需创建。 |
| `rfrpc.toml`，v0.2.0 | 仅整数 `0`–`16`。 | 独立连接预留 `1` 条，复用时为 `0`。 |

填 `0` 关闭预热。若客户端请求的数量超过网关上限，以上限为准。例如，网关保留默认值 `4` 时，可在 `rfrpc.toml` 中固定预留 2 条。

```toml
[transport]
pool_count = 2
```

在网关运行 `rfrps pool -d` 查看上限、目标和空闲数。客户端运行 `rfrpc info -c rfrpc.toml -j`，查看请求数量 `pool_requested` 和实际目标 `pool_target`。v0.3.0 还显示预热模式 `pool_mode` 和正在建立的数量 `pool_connecting`。

自动调整无需额外开关。要[在线修改](#重载)客户端设置，启动前请开启 `local_reload` 和 `dynamic_pool`。要在线修改网关上限，请让所有仍接收新请求的客户端开启 `dynamic_pool_limit`。

### 编解码容量

启动时用 `--codec-capacity` 限制同时进行的压缩和解压任务总数。通常保持 `auto` 即可。此选项只用于 v0.3.0 的原生模式，v0.2.0 请省略。它是命令行参数，不能写入 TOML。

| 值 | 用法 |
|---|---|
| 省略或 `auto` | [启动时的工作线程数](usage_zh.md#工作线程) × 8。双核默认值为 `16`。 |
| 整数 | 有效范围为启动时工作线程数的 2–16 倍。超出时自动调整到最近的边界并提示。例如 `--workers 2` 时可填 `4`–`32`。 |

```sh
rfrps --codec-capacity auto -c rfrps.toml
rfrpc --workers 2 --codec-capacity 12 --config-dir ./clients
```

`--config-dir` 启动的客户端共用这个限额。修改后重启对应程序。用 `rfrpc info -c rfrpc.toml -j` 查看 `codec_capacity`，或用 `rfrps info -j` 查看 `data.config.codecCapacity`。

### TCP 多路复用

在 `rfrpc.toml` 的 `[transport]` 下设置 `multiplex`。短连接频繁时可试用 `true`，长时间传输大文件时可试用 `false`。修改全局设置后重启客户端。

```toml
[transport]
# Enable multiplexing for this client.
multiplex = true
```

网关默认允许复用。在 `rfrps.toml` 的 `[transport]` 下设为 `multiplex = false` 后，请关闭客户端的复用设置，否则该客户端会注册失败。

**按服务设置（v0.3.0）**　`[[services]]` 中的 `multiplex` 优先于客户端默认值。下例让 SSH 使用复用，文件传输使用独立连接。使用 v0.2.0 时，只在 `[transport]` 中设置 `multiplex`。

```toml
[transport]
# The default applies to services without their own override.
multiplex = true

[[services]]
name = "ssh"
port = 6022
target = "127.0.0.1:22"

[[services]]
name = "files"
port = 9000
target = "127.0.0.1:9000"
# Use a dedicated TLS connection for each file transfer.
multiplex = false
compression = "off"
```

QUIC 和 OIDC 必须复用。明文 SCRAM 只能用独立连接。私有中转时，两个客户端分别配置自己到网关的连接。直连不受此选项影响。

- **查看结果**　运行 `rfrps ts` 查看 `MUX` 和 `WORK`。`mixed` 表示两种方式同时使用。运行 `rfrpc info -j` 查看 `default_multiplex` 和各服务的 `multiplex`。需要按 CONNECT 目标分流时，请参阅[共享 TCP 入口](#共享-tcp-入口)。
- **修改单个服务**　启动前开启 `local_reload` 和 `dynamic_services`，修改后用 `rfrpc reload --dry-run` 预览。重载只影响新连接。
- **何时重启**　更改全局默认、首次启用复用或切换已预热的连接类型时，重启客户端。若预热数量也需改变，请开启 `dynamic_pool`，或预先设置 `pool_count = 0`。

### WebSocket 与 WSS

每个网关监听地址选择一种传输协议。直连网关或通过四层负载均衡器透传 TLS 时，在两端已有的 `[transport]` 表中设置以下选项。

```toml
[transport]
# Use WSS when the proxy passes TLS through to rfrps.
protocol = "wss"
websocket_path = "/edge/tunnel"
multiplex = true
```

- **按路径转发的 HTTP 反向代理**　两端选 `protocol = "websocket"`。代理使用 HTTP/1.1，保留原路径及 `Upgrade`、`Connection` 请求头。初始请求的主机名和路径可见，请勿在路径中写入凭据。
- **直连或 TLS 透传**　两端选 `protocol = "wss"`。请让中间代理把 TLS 连接透传到 `rfrps`，在代理上解密会导致连接失败。

两种方式都支持自动证书、自备网关证书和双向 TLS。若网关证书名称与 `server` 中的主机名不同，请在客户端顶层设置 `server_name`。

### 出站代理

在 **`rfrpc.toml`** 配置连接网关时使用的代理。默认直连并使用系统 DNS。只在需要读取环境变量时设置 `proxy_from_env = true`。

| 客户端字段 | 默认值 | 含义 |
|---|---|---|
| `transport.source_ip` | 系统选择 | 本机单播 IP，省略端口。适用于 TCP、WebSocket、WSS 和 QUIC。 原生直连也会限制在这个源地址。 |
| `transport.dial_timeout_ms` | `10000` | 连接网关的总超时时间，100–120000 毫秒，包含 DNS 查询、代理连接和隧道认证。 |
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

**DNS 的适用范围**　`dns_server` 只解析网关或第一跳代理的域名。后续地址由代理解析，内网应用仍用原来的 DNS 设置。指定 DNS 后不会查询系统 `hosts` 文件，查询失败也不会改用系统 DNS。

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

两端都能使用 UDP 时，可将隧道切换到 QUIC。在 `rfrps.toml` 和 `rfrpc.toml` 中修改已有的 `[transport]`，并在网关放通 UDP 7443（或 `listen` 指定的端口）。业务端口仍按各自的协议开放。

```toml
[transport]
# Use this value on both hosts. Allow UDP on the gateway tunnel port.
protocol = "quic"
```

1. 删除两端的 `multiplex = false` 和 `encryption = "off"`。QUIC 要求 TLS 1.3 和复用。确认 `transport.proxy` 和环境代理设置允许直连网关。
2. 校验配置并重启两端。运行 `rfrps ts -T quic` 确认客户端在线。
3. 若网络阻止 UDP，请在两端恢复 `protocol = "tcp"`，重新放通隧道的 TCP 端口并重启。连接失败时不会自动切换协议。

排查公开 UDP 映射时，运行 `rfrps ts -T quic -j` 或 `rfrpc info -j` 查看 `quic_datagrams`。`sent` 和 `received` 是本机发送和接收的数据报计数，`dropped` 为本机丢弃数，`stream_packets` 为通过可靠流发送的包数。重连后清零。请用应用端的收发记录确认实际丢包率。

### 压缩

只在 **`rfrpc.toml`** 中设置 `compression`。`[transport]` 指定客户端默认值，每条 `[[services]]` 可以单独覆盖。两处都省略时使用 `"auto"`。网关无需配置。私有访问端使用自己的 `[transport]` 设置。

| 值 | 作用 | 建议场景 |
|---|---|---|
| `"auto"`（默认） | 根据实际节省的流量自动调整压缩频率。 | 一般服务或内容类型不固定的服务。 |
| `"on"` | 每次都尝试压缩符合条件的数据，可能消耗更多 CPU。 | 日志、文本等容易压缩的数据。 |
| `"off"` | 完全关闭压缩。 | 已加密或已压缩的内容，以及同时包含密钥和外部输入的数据。 |

`"auto"` 和 `"on"` 都允许直接发送原始数据。例如，数据量小于 1 KiB、实际节省不足 10% 或压缩资源繁忙时，流量可能没有明显减少。

下例默认关闭压缩，只对 `public-logs` 服务启用自动压缩。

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

大多数部署可使用 **Token 和自动证书**。两端配置 `[auth]` 并省略 `[tls]`。如需为不同客户端设置独立凭据或端口范围，请使用[具名账户](#隧道账户)。使用独立设备授权 `[[grants]]` 时请省略 `[auth]`。

| 方案 | 网关 | 客户端 |
|---|---|---|
| Token，自动证书 | 在 `[auth]` 或 `[auth.users.NAME]` 中设置密钥。 | 在 `[auth]` 中使用同一密钥。只有具名账户需要 `name`。 |
| Token，[自备网关证书](#自备网关证书) | 保留 Token，在 `[tls]` 中填写网关证书和私钥。 | 保留 Token，使用 `tls.ca_file` 或 `tls.use_system_ca` 验证网关。 |
| [OIDC](#原生-oidc-和外部凭据命令) | 设置账户的 `subject`、`[auth.oidc]` 和 `[tls]`。 | 设置 `auth.name`、令牌来源和网关 CA。 |
| [具名账户 mTLS](#token-与-mtls-混合示例) | 在账户中填写客户端证书或指纹，用 `tls.ca_file` 指定客户端 CA。 | 在 `[auth]` 中填写客户端证书和私钥，在 `[tls]` 中指定网关 CA。 |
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
| `cert_file`、`fingerprint` | 网关的 mTLS 账户 | 二选一。提供客户端公开证书的 PEM 文件，或其 SHA-256 指纹。指纹只替代网关上的 `cert_file`，客户端仍需证书和私钥。 |
| `previous_fingerprint`、`previous_der`、`renewal_der` | 具名 mTLS 账户 | `rfrps id renew-device` 成组生成的临时交付字段。参见[账户证书续期](#token-与-mtls-混合示例)。 |
| `auth.cert_file`、`auth.key_file` | mTLS 账户客户端 | 客户端证书链与私钥。 |
| `subject` | 网关的 OIDC 账户 | 配置的签发者下唯一的签名主体 `sub`。 |
| `tls.mode` | 账户自备证书时填 `"file"` | Token 自动证书时两端省略整个 `[tls]`。独立 mTLS 设备授权省略 `mode`。 |
| `tls.cert_file`、`tls.key_file` | PEM 文件路径 | 在网关填写网关证书和私钥。使用独立 `[[grants]]` 的 mTLS 客户端在这两个字段中填写自己的证书和私钥。 |
| `tls.ca_file` | PEM | mTLS 网关用它验证客户端。客户端配置网关 CA 或启用系统信任根。 |
| `tls.use_system_ca` | `false` | 仅客户端。启用后省略 `ca_file`。 |

**连接密钥**　可以使用网关首次启动时生成的密钥，也可以运行 `openssl rand -base64 32`。将同一行输出原样保存到两端的密钥文件，保留末尾的 `=`。请勿把密钥放在命令参数里。

自定义密钥至少 16 个字符，最多 512 字节。请勿使用纯数字、完整重复的短串、控制字符或首尾空白。升级时可保留 v0.1.1 生成的 43 字符密钥。

**Unix 文件权限**　程序自动生成的配置权限为 `0600`。已有配置内含连接密钥，或通过 `auth.token_file` 引用密钥文件时，若对应文件可被组或其他用户写入，程序会警告并继续。运行账户仍需具备读取权限。

| 权限示例 | v0.3.0 行为 |
|---|---|
| `0600`、`0400` | 推荐用于私有凭据。 |
| `0640`、`0440` | 正常启动，无警告。只授权给可信用户组。 |
| `0644`、`0444` | 正常启动。其他用户可能读到密钥，命令行启动时提醒一次。 |
| `0660`、`0666`、`0777` | 警告后继续读取。其他用户可能篡改配置和连接密钥，请限制写权限。 |

自动发现还会检查工作目录和配置文件的属主。由宿主机上的其他用户管理可信配置时，可以用 `-c` 显式指定文件。服务进程需要文件的读取权限，以及容器内路径上各级目录的执行权限。详见 [Docker 挂载权限](docker_zh.md#挂载文件)。

**自动证书**　使用 Token 时，两端省略 `[tls]` 即可。证书有效期为 90 天，网关会自动续期，重启时重新签发。客户端无需保存证书，换证后继续使用原连接密钥。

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

网关支持全局授权和具名授权。隧道凭据只能用于接入网关，Web 登录和本地管理权限单独配置。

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

在网关的**新建私有目录**中分别运行 `openssl rand -base64 32 > office.token` 和 `openssl rand -base64 32 > home.token`。每台客户端只接收自己的密钥。

在 office 客户端将 `office.token` 放到 `rfrpc.toml` 旁，将原有的 `[auth]` 替换为以下内容。

```toml
[auth]
name = "office"
method = "token"
token_file = "office.token"
```

**请保留 `name = "office"`。** 省略时客户端会请求全局授权，本例未配置全局凭据，登录会失败。即使 `client_id = "office"`，仍需填写账户名。

也可以将 `office.token` 放入新的客户端目录，在该目录运行 `rfrpc -s gateway.example.net --user office --key-file office.token -m 6000:8080`。请替换网关地址。首次注册成功后，客户端会保存账户名、密钥文件路径和映射。

- **全局授权**　在 `[auth]` 下直接配置凭据。只填写 `allow_ports` 会限制可用端口，不会启用全局登录。仅使用具名账户时，省略全局凭据即可。
- **具名授权**使用 `[auth.users.NAME]` 中的独立凭据。客户端填写 `auth.name` 后，只验证指定账户，认证失败不会回退到全局授权。名称区分大小写，允许 1–64 个 ASCII 字母、数字、点、下划线或连字符。TOML 中含点的名称需加引号。
- 使用自动证书时，请为账户选择不含敏感信息的名称。若需要在发送账户名前验证网关身份，请使用[自备网关证书](#自备网关证书)。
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

- **预览过期**　凭据、配置版本或受影响的会话发生变化时，请重新预览。启用已被路由引用的账户前，先核对受影响的映射数，再使用 `--if-preview` 应用。
- **检查结果**　运行 `rfrps info -j`，查看 `data.config.usersRevision`、`usersEnabled` 和 `usersDisabled`。撤销账户会断开其全部连接。
- **何时重启**　新增 TLS 认证要求、更换 OIDC 签发者或修改外部凭据命令时重启网关。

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

**为具名账户续签证书**

1. 在客户端开启 `auto_renew_device = true`，指定 `tls.ca_file`。账户名和端口保持不变。
2. 在签发端执行 `rfrps id renew-device`，通过 `--grant issued/grant.toml` 指定原授权文件。
3. 用生成的 `renewal.toml` 替换网关上的账户条目并[重载用户](#隧道账户)。
4. 确认客户端使用新证书重连后，用新的 `grant.toml` 替换临时条目，再次重载用户。

### 原生 OIDC 和外部凭据命令

使用[网关](examples/oidc/rfrps.toml)和[客户端](examples/oidc/rfrpc.toml)模板前，请准备可用的 HTTPS 身份服务。将 `gateway.example.net`、`id.example.net`、证书路径和令牌声明值改成实际配置。示例只在网关回环地址监听业务端口。没有身份服务的部署可直接使用 Connection Key。

1. 为网关准备证书，两端设置 `tls.mode = "file"`。客户端用 `tls.ca_file` 或 `tls.use_system_ca` 验证网关。OIDC 要求 TLS 1.3，TCP、WS、WSS 和 QUIC 都自动使用复用。显式关闭加密或设置 `multiplex = false` 会报错。
2. 网关的 `auth.oidc.issuer` 填 HTTPS 签发者地址，`audience` 填期望的受众。服务发现和公钥下载均使用 HTTPS。在 `[auth.users.studio]` 设置 `method = "oidc"` 并将 `subject` 设为签名主体 `sub`。客户端填写 `auth.name = "studio"`。
3. 客户端从下表选择一种令牌来源。文件相对路径以配置目录为准。仅允许可信用户修改凭据文件和可执行程序。
4. 使用 `rfrps verify -c rfrps.toml` 和 `rfrpc verify -c rfrpc.toml` 离线检查配置和本地文件。网关在登录时验证签名和声明。用 `-c` 分别启动后，执行 `rfrpc info -c rfrpc.toml -j` 查看在线令牌到期时间 `oidc_expires_at`（Unix 秒）、续期成功次数 `oidc_refreshes` 和失败次数 `oidc_refresh_failures`。 若客户端 8080 端口提供 HTTP 服务，在网关运行 `curl -fsS http://127.0.0.1:6000/` 检查映射。

| 客户端 `[auth.oidc]` 字段 | 使用说明 |
|---|---|
| `token_file` | 文件只放一行 JWT 访问令牌。登录和续期时读取。更新时先写好新文件，再替换旧文件。 |
| `token_command` | 每次需要令牌时执行经显式授权的命令。使用下方参数数组格式，命令应输出访问令牌。 |
| `token_endpoint`、`client_id`、`client_secret_file` | 通过 HTTPS 和 HTTP Basic 发起 OAuth 客户端凭据授权。此处的 OAuth 客户端 ID 与顶层的 rfrp ID 相互独立。续期时重新读取密钥文件。可选的 `scope` 和 `audience` 会发给令牌端点。 |

网关和使用 `token_endpoint` 的客户端可设置 `auth.oidc.ca_file`，用指定的 PEM 证书包替代系统根证书来验证身份服务。客户端通过 `tls.ca_file` 或 `tls.use_system_ca = true` 单独验证网关。两条连接都必须验证证书。HTTPS 地址中不能包含用户凭据、查询参数或片段。

**令牌要求**　使用签名的 JWT 访问令牌，`typ` 为 `at+jwt` 或 `application/at+jwt`，最大 12 KiB。不能使用 ID 令牌或不透明令牌。登录失败时，核对签发者、受众、主体、到期时间和 `nbf`（如有）。

**续期失败**　请在原令牌到期前提供同一身份、有效期更长的令牌。到期后连接会断开，映射会释放。网关不在线查询令牌撤销状态。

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

**这种方式不会加密业务流量。** 仅在另有保护的网络中使用。

1. 运行 `rfrps id scram --name studio --ports 6000 --out credentials` 生成凭据。
2. 两端都使用 TCP，在 `[transport]` 下设置 `encryption = "off"`，省略 `[auth]`、`[tls]`、证书续期及 TLS 重载选项。
3. 在网关配置末尾追加一份生成的 `grant.toml`，把 `verifier.json` 放在网关配置旁。
4. 客户端省略 `client_id` 和 `server_name`，将 `password.txt` 放在客户端配置旁，添加以下设置。

```toml
[scram]
# Match the gateway grant. Transfer only the generated password to the client.
username = "studio"
password_file = "password.txt"
```

`scram.username` 的命名规则与 `client_id` 相同。`scram.password_file` 指向生成的 `password.txt`。密码必须为 32–512 个可打印的非空格 ASCII 字符，末尾可有换行。每个凭据文件最多 4096 字节。请限制文件读取权限，网关使用生成的 `verifier.json`，无需手动编辑。

## 管理页面与凭据

手写 `rfrps.toml` 时，省略 `[web]` 即关闭管理页面。需要在本机使用时，添加下表并**替换密码**，重启网关后打开 [http://127.0.0.1:7500/](http://127.0.0.1:7500/)。

首次无配置启动时，`rfrps` 默认启用管理页并生成 `admin` 密码。如需跳过，请在首次启动时运行 `rfrps --no-web`。已有配置请改用 `web.enabled = false`。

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
| `web.password_hash` | 未设置 | 自动生成的管理密码哈希。请使用下方重置命令更新。手动提供时使用带盐的 Argon2id v19，内存 19456–65536 KiB、迭代 2–6、并行度 1–4。不能同时配置 `web.viewer`。 |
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

在网关主机上运行 `curl -fsS http://127.0.0.1:9091/metrics` 检查示例配置。用 `rfrps info -j` 核对 `data.config.metricsListen`。`/healthz` 可用于检查可用性。指标无需认证，请只允许可信程序访问。

在与网关共用回环地址的 Prometheus 中添加以下采集任务。

```yaml
scrape_configs:
  - job_name: rfrps
    static_configs:
      - targets: ["127.0.0.1:9091"]
```

使用 Docker Compose 时，假设网关服务名为 `gateway`，可以为可信采集器设置 `network_mode: "service:gateway"`。仅加入同一个桥接网络无法共享回环地址。无需发布指标端口。使用宿主机网络时，回环地址属于宿主机。远程监控建议由本地采集器转发样本。

| 指标 | 查看什么 |
|---|---|
| `rfrp_native_uptime_seconds` | 网关已运行的秒数。 |
| `rfrp_native_sessions` | 在线客户端会话数。 |
| `rfrp_native_pending_work_requests` | 等待分配连接的请求数。 |
| `rfrp_native_mappings`、`rfrp_native_connections` | 按 `type` 查看映射数、活动连接或 UDP 来源关联数。 |
| `rfrp_native_payload_bytes_total`、`rfrp_native_framed_bytes_total` | 分别查看业务字节数和包含帧开销的字节数。按 `direction` 选择 `to_client` 或 `from_client`。 |

v0.3.0 在工作流关闭时更新累计字节。此后的版本在每次抓取时计入活动连接已转发的字节，活动数也会排除池中空闲的共享 HTTP 工作流。`to_client` 表示网关发往 rfrpc，`from_client` 表示 rfrpc 发往网关。帧字节包含 rfrp 帧头，不含底层传输开销。两项字节指标均不含 SSH 和点对点直连流量。

客户端重连后继续累计，网关重启后清零。需要按端口查看流量时，请打开[网关管理页面](usage_zh.md#查看运行状态)。

按上面的采集任务名称配置后，可用以下查询查看各方向最近 5 分钟平均每秒转发的业务字节数。

```promql
sum by (instance, direction) (rate(rfrp_native_payload_bytes_total{job="rfrps"}[5m]))
```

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

请用运行客户端的系统用户操作。重载前需在客户端启用 `local_reload = true` 和下表中的相关选项。首次开启这些选项时请重启客户端。[排空](usage_zh.md#排空与停止客户端)期间无法重载或写入 Store。

修改原配置后，先校验和预览，再用返回的 `preview_id` 替换示例中的 `PREVIEW_ID`。编号过期时请重新预览。

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload -c rfrpc.toml --dry-run -j
# Replace PREVIEW_ID with the ID returned by this client.
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
rfrpc status -c rfrpc.toml
```

| 修改内容 | 生效方式 |
|---|---|
| 仅客户端目标地址 | 开启 `local_reload`。已有连接通常仍使用原目标。 |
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

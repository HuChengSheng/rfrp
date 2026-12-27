# frp 兼容模式映射示例

[English](frp-examples.md) · [frp 兼容总览](frp_zh.md) · [配置与运维](frp-settings_zh.md) · [58 项功能对照表](frp_zh.md#frp-功能兼容对照表)

沿用[本机示例](frp_zh.md#在一台机器上试通)的连接、认证和 TLS 配置。每次试一个场景。`[[proxies]]` 替换提供端 `frpc.toml` 的代理块，`[[visitors]]` 放在独立访问端的 `visitor.toml` 中，网关选项和 `[[httpPlugins]]` 写入 `frps.toml`。各文件的顶层字段放在第一个表头之前。标注为 rfrp 扩展的字段只能由相应的 Rust 端读取。

[SSH](#通过-tcp-访问-ssh) · [TCPMUX](#tcpmux) · [HTTP](#http-路由) · [UDP](#udp-与-dns) · [Unix 套接字](#unix-套接字) · [静态文件](#静态文件) · [HTTPS](#https) · [STCP/SUDP](#stcp-与-sudp) · [XTCP](#xtcp) · [插件](#插件) · [SSH 网关](#ssh-网关) · [VirtualNet](#virtualnet)

## 通过 TCP 访问 SSH

将内网 `22` 端口映射到网关 `6000`（网关 `allowPorts` 需包含 `6000`），通过 `ssh -p 6000 dev@<网关IP>` 连接：

```toml
[[proxies]]
name = "build-shell"
type = "tcp"
localIP = "127.0.0.1"
localPort = 22
remotePort = 6000
```

## TCPMUX

多台内网 SSH 服务通过 HTTP `CONNECT` 共用网关一个端口（网关 `frps.toml` 添加 `tcpmuxHTTPConnectPort = 6100`）：

```toml
[[proxies]]
name = "build-a"
type = "tcpmux"
multiplexer = "httpconnect"
customDomains = ["build-a.test"]
localIP = "127.0.0.1"
localPort = 22
```

访问方式：`ssh -o 'ProxyCommand=nc -X connect -x 127.0.0.1:6100 %h %p' dev@build-a.test`（若启用 CONNECT 密码认证，请同时填写 `httpUser` 与 `httpPassword`）。

## HTTP 路由

网关 `frps.toml` 添加 `vhostHTTPPort = 6080`，客户端按域名与路径分流：

```toml
[[proxies]]
name = "guide"
type = "http"
customDomains = ["guide.test"]     # 或配网关 subDomainHost 后改用 subdomain = "guide"
locations = ["/"]                 # 可选路径前缀，如 ["/", "/api/"]
localIP = "127.0.0.1"
localPort = 8080
hostHeaderRewrite = "localhost:8080"
# httpUser = "reader"             # 可选 HTTP Basic 认证
# httpPassword = "REPLACE_ME"
```

验证：`curl -fsSi -H 'Host: guide.test' http://127.0.0.1:6080/`。注意：`rfrps` 会用直连访客 IP 重置 `X-Forwarded-For`（而非在客户端伪造头后追加）。

## UDP 与 DNS

转发内网 UDP 服务（如本地 `53` 端口 DNS；Docker 部署记得额外发布 `6000/udp`）：

```toml
[[proxies]]
name = "lab-dns"
type = "udp"
localIP = "127.0.0.1"
localPort = 53
remotePort = 6000
```

用 `dig @127.0.0.1 -p 6000 example.org A +notcp` 验证。`udpPacketSize` 两端默认均为 1500 字节。要传输 8192 字节的 UDP 数据报，请在 `frps.toml` 和 `frpc.toml` 的顶层都设置 `udpPacketSize = 9000`，并在客户端设置 `transport.wireProtocol = "v2"`。重启两端。超过 7400 字节时需要双方协商 `binary-v1`，只切换到 v2 不会扩大默认包长。

## Unix 套接字

将网关 TCP 请求转发给客户端本机的 Unix 域套接字（仅 Unix 客户端）：

```toml
[[proxies]]
name = "local-api"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "unix_domain_socket"
unixPath = "/tmp/guide.sock"
```

## 静态文件

无需额外部署 Web 服务器，直接由客户端对外提供本地目录文件：

```toml
[[proxies]]
name = "handbook"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "static_file"
localPath = "./public"
# stripPrefix = "docs"
```

## HTTPS

网关 `frps.toml` 添加 `vhostHTTPSPort = 6443`，支持两种常见做法：

1. **SNI 透传给内网 TLS 后端**：
   ```toml
   [[proxies]]
   name = "secure-guide"
   type = "https"
   customDomains = ["app.example.com"]
   localIP = "127.0.0.1"
   localPort = 8443
   ```
2. **由客户端插件解密 HTTPS 后转给本地 HTTP 8080**：将上面两行 `local*` 替换为：
   ```toml
   [proxies.plugin]
   type = "https2http"          # 回源也需 HTTPS 时改用 "https2https"（rfrpc 可加 rfrpBackendCAFile 验签）
   localAddr = "127.0.0.1:8080"
   crtPath = "site.crt"
   keyPath = "site.key"
   ```

> **仅 `rfrps` 支持网关解密扩展。** 在 `frps.toml` 中移除 `vhostHTTPPort` 或将其设为 `0`，确保启用 `transport.tls.force = true` 及非空 Token 或 OIDC 认证。为 `[rfrpVhostTLS]` 设置独立的 `port`、`serverNames`、`certFile` 和 `keyFile`。端口不能与 `vhostHTTPSPort` 等其他监听冲突。客户端注册普通 `http` 代理。

## STCP 与 SUDP

网关不开放业务端口。提供端和访问端使用同一份随机业务密钥 `GUIDE_KEY`。在可信环境生成一次，通过安全渠道分发给这两个进程。XTCP 使用独立的 `DIRECT_KEY`。不要在两端分别生成不同的值。以下为本机演示，两端从同一个终端继承变量，或由各自的服务管理器注入。

```sh
GUIDE_KEY=$(openssl rand -hex 32) || exit 1
DIRECT_KEY=$(openssl rand -hex 32) || exit 1
export GUIDE_KEY DIRECT_KEY
```

每个启动终端都应先检查所需的变量。配置校验不一定能发现空变量。以下 STCP 示例使用 TCP 后端。

```sh
: "${GUIDE_KEY:?Set GUIDE_KEY before starting the process}"
```

```toml
# 提供端 frpc.toml
[[proxies]]
name = "private-guide"
type = "stcp"
secretKey = "{{ .Envs.GUIDE_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

```toml
# 访问端 visitor.toml（复制公共连接配置后添加）
[[visitors]]
name = "read-guide"
type = "stcp"
serverName = "private-guide"
secretKey = "{{ .Envs.GUIDE_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
```

启动提供端和访问端后，用 `curl -fsS http://127.0.0.1:6200/` 验证 STCP 转发到本地 HTTP 应用。

**SUDP** 需将两端 `type` 改为 `"sudp"`，提供端指向 UDP 后端。例如本机有监听 `127.0.0.1:53` 的 DNS 服务时，设置 `localPort = 53`，在访问端运行 `dig @127.0.0.1 -p 6200 example.org A +notcp`。

## XTCP

点对点直连（需在两端顶层配置可达的 `natHoleStunServer = "stun.example.com:3478"`），强烈建议保留上面的 STCP（将 STCP 访问端 `bindPort` 设为 `-1`）作为 `fallbackTo` 自动回退：

```sh
: "${DIRECT_KEY:?Set DIRECT_KEY before starting the process}"
```

```toml
# 提供端 frpc.toml 追加
[[proxies]]
name = "guide-direct"
type = "xtcp"
secretKey = "{{ .Envs.DIRECT_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

```toml
# 访问端 visitor.toml 追加
[[visitors]]
name = "open-guide"
type = "xtcp"
serverName = "guide-direct"
secretKey = "{{ .Envs.DIRECT_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
protocol = "quic"               # 或 "kcp"
fallbackTo = "read-guide"
fallbackTimeoutMs = 2000
```

可用 `rfrpc path -c visitor.toml --mode frp -n open-guide -j` 查看实际选路结果。

## 插件

### 客户端插件

| 插件类型 | 用途与说明 |
|---|---|
| `http2http` / `http2https` | 转发至 HTTP/HTTPS 后端（`rfrpc` 可选配 `rfrpBackendCAFile` 校验后端证书）。 |
| `https2http` / `https2https` / `tls2raw` | 在客户端终止访客 TLS，再向 `localAddr` 转发 HTTP、HTTPS 或原始 TCP 字节流。 |
| `http_proxy` / `socks5` | 提供正向 HTTP 或 SOCKS5（仅支持 TCP `CONNECT`）代理，请务必开启认证并限制访问来源。 |
| `static_file` / `unix_domain_socket` / `virtual_net` | 分别见[静态文件](#静态文件)、[Unix 套接字](#unix-套接字)与 [VirtualNet](#virtualnet)。 |

### 网关插件

在 `frps.toml` 中向外部策略服务注册 HTTP 管理回调（支持 `Login`、`NewProxy`、`CloseProxy`、`Ping`、`NewWorkConn`、`NewUserConn`）：

```toml
[[httpPlugins]]
name = "port-policy"
addr = "127.0.0.1:9100"
path = "/admit"
ops = ["NewProxy"]
```

## SSH 网关

在 `rfrps --mode frp` 上启用 SSH 网关后，内网机器可直接用 OpenSSH 注册映射。SSH 的用户名固定为 `v0`。普通 `frpc` 的 Token 登录和[原生 SSH 公钥转发](configuration_zh.md#ssh-反向转发)不受影响。

**使用公钥。** 在网关生成主机密钥 `ssh-keygen -t ed25519 -N '' -f ssh_host`，已有主机密钥请继续使用。在内网机器生成 `ssh-keygen -t ed25519 -C team -f guide_id`，只把 `guide_id.pub` 交给网关。把以下字段加到 `frps.toml` 顶层，确认 `allowPorts` 允许 `6000`，再启动或重启网关。

```toml
sshTunnelGateway.bindPort = 6022
sshTunnelGateway.privateKeyFile = "ssh_host"
sshTunnelGateway.authorizedKeysFile = "guide_id.pub"   # 使用不含附加选项的标准公钥行
```

一旦配置 `authorizedKeysFile`，SSH 只接受授权公钥，不能回退到密码。每个公钥单独一行，非空注释决定映射归属。首次连接时，用可信渠道取得的 `rfrps ssh` 主机指纹与 OpenSSH 显示的指纹核对。将下方地址换成实际网关地址。

```sh
ssh -T -o IdentitiesOnly=yes -o ExitOnForwardFailure=yes -i guide_id -p 6022 -R :80:127.0.0.1:8080 v0@203.0.113.10 tcp --proxy_name via-ssh --remote_port 6000
```

**使用 Token（v0.3.1 之后的源码版本）。** 如果不使用公钥，省略 `sshTunnelGateway.authorizedKeysFile`，配置[非空 frp Token](frp-settings_zh.md#token)并重启网关。核对主机指纹后，在 SSH 密码提示中输入该 Token。SSH 密码上限为 4096 字节。旧脚本要移除代理声明中的 `-t` 或 `--token`，无人值守部署推荐改用公钥。此登录方式不适用于官方 `frps` 或已发布的 rfrp v0.3.1。

```sh
ssh -T -o PreferredAuthentications=password -o ExitOnForwardFailure=yes -p 6022 -R :80:127.0.0.1:8080 v0@203.0.113.10 tcp --proxy_name via-ssh --remote_port 6000
```

两种方式选一种。`-R` 中的 `80` 标识 SSH 转发通道，实际映射端口由 `--remote_port 6000` 指定。看到 `RemoteAddress` 后再访问服务。

## VirtualNet

使用 Linux TUN 连接两端虚拟网段，需要 TUN 权限。两端先准备[同一份业务密钥](#stcp-与-sudp)，再把以下片段加到各自的公共连接配置中。

```sh
: "${GUIDE_KEY:?Set GUIDE_KEY before starting the process}"
```

```toml
# 提供端 frpc.toml
featureGates.VirtualNet = true
virtualNet.address = "10.83.0.1/24"

[[proxies]]
name = "guide-net"
type = "stcp"
secretKey = "{{ .Envs.GUIDE_KEY }}"
transport.useEncryption = true
[proxies.plugin]
type = "virtual_net"
```

```toml
# 访问端 visitor.toml
featureGates.VirtualNet = true
virtualNet.address = "10.83.0.2/24"

[[visitors]]
name = "network-peer"
type = "stcp"
serverName = "guide-net"
secretKey = "{{ .Envs.GUIDE_KEY }}"
bindPort = -1
transport.useEncryption = true
[visitors.plugin]
type = "virtual_net"
destinationIP = "10.83.0.1"
```

# frp 兼容模式映射示例

[English](frp-examples.md) · [单端替换指南](frp_zh.md) · [配置与运维](frp-settings_zh.md) · [功能对照表](frp_zh.md#frp-功能兼容对照表)

以下示例适用于 **rfrpc → frps**、**frpc → rfrps**，也适用于两端都运行 `--mode frp` 的组合。对照版本为 frp v0.72.0。标注**仅 rfrpc** 或**仅 rfrps** 的设置只写在该程序读取的文件中。

1. 先用 [frps.toml](examples/frp/frps.toml) 和 [frpc.toml](examples/frp/frpc.toml) 完成[本机 TCP 测试](frp_zh.md#在一台机器上试通)，保留令牌、证书和传输设置。
2. **每次单独试一节**。替换 frpc.toml 中原有的 `[[proxies]]` 块。网关设置写入 frps.toml。客户端顶层字段放在首个 `[[proxies]]` 或 `[[visitors]]` 之前。
3. 校验修改过的配置。网关配置有变化时先重启网关，再按[对应组合的命令](frp_zh.md)启动客户端。除标明访问端的示例外，在网关主机执行探测。基础配置绑定回环地址。客户端分机部署时，按本机测试中的说明修改监听地址和网关地址。

[SSH](#通过-tcp-访问-ssh) · [TCPMUX](#tcpmux) · [HTTP](#http-路由) · [UDP](#udp-与-dns) · [Unix 套接字](#unix-套接字) · [文件](#静态文件) · [HTTPS](#https) · [STCP/SUDP](#stcp-与-sudp) · [XTCP](#xtcp) · [插件](#插件) · [SSH 网关](#ssh-网关) · [VirtualNet](#virtualnet)

## 通过 TCP 访问 SSH

内网主机已运行 SSH 服务并装有客户端时，可直接用 TCP 映射。示例网关的 `allowPorts` 已允许 6000。

```toml
[[proxies]]
name = "build-shell"
type = "tcp"
localIP = "127.0.0.1"
localPort = 22
remotePort = 6000
```

用后端已有账户执行 `ssh -p 6000 dev@127.0.0.1`，核对**后端**主机密钥。内网主机只装了 OpenSSH 时，使用下文的 [SSH 网关](#ssh-网关)。

## TCPMUX

两台 SSH 服务共用一个网关端口时，在 frps.toml 增加 `tcpmuxHTTPConnectPort = 6100`。保持 `tcpmuxPassthrough` 关闭，让网关处理 HTTP CONNECT 请求。每个客户端可以注册不同的目标名。

```toml
[[proxies]]
name = "build-a"
type = "tcpmux"
multiplexer = "httpconnect"
customDomains = ["build-a.test"]
localIP = "127.0.0.1"
localPort = 22

[[proxies]]
name = "build-b"
type = "tcpmux"
multiplexer = "httpconnect"
customDomains = ["build-b.test"]
localIP = "127.0.0.1"
localPort = 2222
```

安装 OpenBSD netcat 后，用 CONNECT 请求里的目标名选择服务。把 `build-a.test` 换成 `build-b.test` 即可选择另一台。直接 SSH 到 6100 缺少分流所需的目标名。

```sh
ssh -o 'ProxyCommand=nc -X connect -x 127.0.0.1:6100 %h %p' dev@build-a.test
```

**网关差异**　请同时填写 TCPMUX 用户名和密码。frps v0.72.0 在用户名为空时不校验 CONNECT 凭据，rfrps 仍会校验已配置的密码。按 CONNECT 目标分流用 TCPMUX，要让多个连接共用隧道请设置 [TCP 多路复用](frp-settings_zh.md#传输)。

## HTTP 路由

在 frps.toml 增加 `vhostHTTPPort = 6080`，继续使用 8080 上的测试后端。下面的映射按域名和路径前缀匹配请求。

```toml
[[proxies]]
name = "guide"
type = "http"
customDomains = ["guide.test"]
locations = ["/"]
localIP = "127.0.0.1"
localPort = 8080
hostHeaderRewrite = "localhost:8080"
requestHeaders.set.X-Entry = "guide"
responseHeaders.set.X-Route = "guide"
```

```sh
curl -fsSi -H 'Host: guide.test' http://127.0.0.1:6080/
```

响应应包含 `X-Route: guide` 和测试页内容。网关先按访问时的 Host 选择映射，再把 Host 改为后端所需的值。

| 需求 | 修改方法 | 如何核对 |
|---|---|---|
| URL 分流 | 同域增加一条不同名的 HTTP 映射，设置 `locations = ["/api/"]`，指向另一个本地端口。 | 匹配最长前缀，后端仍会收到 `/api/`。 |
| 子域名 | 网关设置 `subDomainHost = "lab.test"`，客户端将 `customDomains` 换成 `subdomain = "guide"`。 | 请求使用 `Host: guide.lab.test`。保留该后缀用于子域名，配置泛域名解析。 |
| Basic 认证 | 在映射内设置 `httpUser` 和 `httpPassword`。远程访问请使用 HTTPS。 | 不带凭据应返回 401。用户名为 `reader` 时，用 `curl -u reader` 交互输入密码。 |
| 请求头与响应头 | `requestHeaders.set` 发往后端，`responseHeaders.set` 返回访问端。 | 分别核对后端日志和响应头。 |

**来源地址差异**　frps v0.72.0 在原有 `X-Forwarded-For` 后追加对端地址。rfrps 先将它设为直连对端 IP，再应用显式请求头规则。有前置反向代理时，应用可能只看到前置代理的 IP。迁移按 IP 放行的规则前，请先检查应用实际收到的地址。原始字节流见 [PROXY 协议](frp-settings_zh.md#来源地址)。

要在本机复现差异，请让 8080 上的后端记录请求头。前面的 Python 静态文件服务默认不打印这些头。向网关发送以下请求，再查看**后端日志**。

```sh
curl -fsS -H 'Host: guide.test' -H 'X-Forwarded-For: 192.0.2.10' http://127.0.0.1:6080/
```

| 网关 | 后端收到的 `X-Forwarded-For` | 后端收到的 `Host` |
|---|---|---|
| frps v0.72.0 | `192.0.2.10, 127.0.0.1` | `localhost:8080` |
| rfrps 兼容模式 | `127.0.0.1` | `localhost:8080` |

此处 `192.0.2.10` 来自请求本身。只有经过可信代理校验的来源地址才能用来判断访问权限。

## UDP 与 DNS

若客户端主机的回环地址 53 端口运行着 DNS 解析器，可使用以下映射，再执行 `dig @127.0.0.1 -p 6000 example.org A +notcp`。离线解析器请换成本地域名。

```toml
[[proxies]]
name = "lab-dns"
type = "udp"
localIP = "127.0.0.1"
localPort = 53
remotePort = 6000
```

Docker 需单独发布 `6000/udp`。DNS 客户端若会回退到 TCP，还需配置 TCP 映射。请限制解析器的访问来源。rfrp 的 v1 线路单包上限为 7,400 字节。v2 仍受 `udpPacketSize` 和各段容量限制。详见 [IPv6 作用域与大包](frp_zh.md#ipv6-与-udp)。

## Unix 套接字

用**客户端主机**上的流式套接字替换 `localIP` 和 `localPort`。如果套接字提供 HTTP 服务，执行 `curl -fsS http://127.0.0.1:6000/` 验证。

```toml
[[proxies]]
name = "local-api"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "unix_domain_socket"
unixPath = "/tmp/guide.sock"
```

rfrpc 需要 Unix 系统及访问套接字的权限。使用应用专用的套接字。容器部署时，该路径必须在客户端容器内可见。

## 静态文件

停止示例 HTTP 后端。客户端可直接提供 `public` 目录中的文件。凭据保存在该目录之外，从其上级目录启动客户端。

```toml
[[proxies]]
name = "handbook"
type = "tcp"
remotePort = 6000
[proxies.plugin]
type = "static_file"
localPath = "./public"
```

执行 `curl -fsS http://127.0.0.1:6000/`，应仍能读到示例首页。插件支持 `stripPrefix`，也可单独配置 `httpUser` 和 `httpPassword`。

## HTTPS

在 frps.toml 增加 `vhostHTTPSPort = 6443`。本地证书测试使用 `localhost`，实际部署换成站点证书里的域名。网关按 TLS 的 SNI 选择映射。

```toml
[[proxies]]
name = "secure-guide"
type = "https"
customDomains = ["localhost"]
localIP = "127.0.0.1"
localPort = 8443
```

**TLS 透传**　在 8443 运行 TLS 后端。浏览器收到的是后端证书。网关的 `transport.tls.certFile` 用于网关和隧道客户端之间的另一条连接。

**本地 HTTP 后端**　要使用原来的 8080 HTTP 服务，将上面两行 `local` 字段换成以下插件块。在客户端单独准备站点证书和私钥。网关私钥始终留在网关。

```toml
[proxies.plugin]
type = "https2http"
localAddr = "127.0.0.1:8080"
crtPath = "site.crt"
keyPath = "site.key"
```

```sh
curl -fsS --resolve localhost:6443:127.0.0.1 --cacert site.crt https://localhost:6443/
```

`--cacert` 使用站点的签发 CA 或测试用自签证书。回源也要加密时，改用 `https2https` 并指向 TLS 后端。

**后端校验差异**　frpc v0.72.0 和 rfrpc 的 `http2https`、`https2https` 插件默认都不验证后端证书。rfrpc 可在 `[proxies.plugin]` 下增加 `rfrpBackendCAFile = "origin-ca.pem"` 开启校验。`localAddr` 中的主机名应与后端证书匹配。该字段仅供 rfrpc 使用。

**仅 rfrps** 支持通过 `[rfrpVhostTLS]` 在网关终止 TLS。使用 `http` 映射，关闭 `vhostHTTPPort`，在该表中设置 `port`、`serverNames`、`certFile` 和 `keyFile`。需要独立端口、强制隧道 TLS 及非空 Token 或 OIDC。官方 frpc 仍可注册这条 HTTP 映射。

## STCP 与 SUDP

运行第二个客户端作为访问端。仅将 `[[proxies]]` 之前的公共客户端配置复制到 `visitor.toml`。后端继续监听 8080。用 `openssl rand -hex 32` 生成一次私有服务密钥，在校验和启动前为两个客户端设置相同的环境变量 `GUIDE_KEY`，与网关 Token 分开保存。

**提供端 · frpc.toml**

```toml
[[proxies]]
name = "private-guide"
type = "stcp"
secretKey = "{{ .Envs.GUIDE_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

**访问端 · visitor.toml**

```toml
[[visitors]]
name = "read-guide"
type = "stcp"
serverName = "private-guide"
secretKey = "{{ .Envs.GUIDE_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
```

启动 `rfrpc --mode frp -c visitor.toml` 或 `frpc -c visitor.toml`。在**访问端**运行 `curl -fsS http://127.0.0.1:6200/`。网关无需开放 6200。两端的 `user` 不同时，提供端用 `allowUsers` 授权，访问端用 `serverUser` 指定提供端所属用户。

使用 **SUDP** 时把两处类型都改成 `sudp`，提供端改指向 UDP 后端，例如 53 端口。在访问端运行 `dig @127.0.0.1 -p 6200 example.org A +notcp`。访问端按 UDP 来源分别维护回包路径。

## XTCP

保留上面的 STCP 配对。将其访问端的 `bindPort` 改为 `-1`，只用于回退。两份客户端配置顶层均设置可达的 `natHoleStunServer`，例如 `"stun.lab.test:3478"`，请替换成自己的 STUN 服务。另生成一个双方共用的随机密钥，放入 `DIRECT_KEY`。分别追加以下配置块。

```toml
# frpc.toml
[[proxies]]
name = "guide-direct"
type = "xtcp"
secretKey = "{{ .Envs.DIRECT_KEY }}"
localIP = "127.0.0.1"
localPort = 8080
```

```toml
# visitor.toml
[[visitors]]
name = "open-guide"
type = "xtcp"
serverName = "guide-direct"
secretKey = "{{ .Envs.DIRECT_KEY }}"
bindAddr = "127.0.0.1"
bindPort = 6200
protocol = "quic"
fallbackTo = "read-guide"
fallbackTimeoutMs = 2000
```

`serverName` 指向提供端映射，`fallbackTo` 指向**本地 STCP 访问端**。再次运行上面的 curl。请求成功只能说明服务可达。在 rfrpc 上执行 `rfrpc path -c visitor.toml --mode frp -n open-guide -j` 确认实际路径。

**客户端差异**　rfrpc 支持通过 IPv4 建立 QUIC 或 KCP 直连，NAT 候选选择与 frpc 有差异。未配置回退时，直连失败的请求可能超时。**仅 rfrpc** 可在 XTCP 访问端配置 `rfrpRelayOnly = true`，要求已启用 STCP 回退，跳过探测和直连。

## 插件

### 客户端插件

在对应的映射下放置一个 `[proxies.plugin]`。保留官方 frpc 时，客户端插件行为由其版本决定。替换为 rfrpc 时见[插件实测列表](frp_zh.md#客户端插件)。

| 插件 | rfrpc 用法与限制 |
|---|---|
| `http2http`、`http2https` | `localAddr` 指向 HTTP 或 HTTPS 后端。后者支持通过 `rfrpBackendCAFile` 验证证书。 |
| `https2http`、`https2https` | 客户端终止站点 TLS。`crtPath` 和 `keyPath` 见 [HTTPS](#https)。 |
| `tls2raw` | 终止 TLS 后向 `localAddr` 转发原始字节，适合非 HTTP 协议。 |
| `http_proxy`、`socks5` | 限制可连接代理的来源。SOCKS5 仅支持 TCP CONNECT，拒绝 BIND 和 UDP ASSOCIATE。 |
| `static_file`、`unix_domain_socket`、`virtual_net` | 见[静态文件](#静态文件)、[本地套接字](#unix-套接字)与 [VirtualNet](#virtualnet)。 |

### 网关插件

网关上已有策略服务时，可在 frps.toml 注册回调。只声明该服务能处理的操作。

```toml
[[httpPlugins]]
name = "port-policy"
addr = "127.0.0.1:9100"
path = "/admit"
ops = ["NewProxy"]
```

frp 回调可接受、拒绝或请求改写。rfrps 支持 `Login`、`NewProxy`、`CloseProxy`、`Ping`、`NewWorkConn` 和 `NewUserConn`。它会拒绝改写已登录的身份、工作连接归属以及注册时的映射名或类型。插件若负责重命名映射，请先把命名规则移到客户端配置再换网关。

## SSH 网关

此方式用 OpenSSH 客户端代替 frpc。先停止示例隧道客户端，释放 6000。在 frps.toml 增加下列设置。网关使用专用的无口令主机私钥 `ssh_host`。用户私钥 `guide_id` 留在 SSH 客户端，仅将其公钥交给网关。

```toml
sshTunnelGateway.bindPort = 6022
sshTunnelGateway.privateKeyFile = "ssh_host"
sshTunnelGateway.authorizedKeysFile = "guide_id.pub"
```

本机演示可在私有工作目录中创建两把密钥。启动网关后，核对主机指纹再接受连接。

```sh
ssh-keygen -t ed25519 -f ssh_host -N '' -C gateway
ssh-keygen -t ed25519 -f guide_id -C guide
ssh-keygen -lf ssh_host.pub
```

```sh
ssh -T -o IdentitiesOnly=yes -o ExitOnForwardFailure=yes -i guide_id -p 6022 \
  -R :80:127.0.0.1:8080 v0@127.0.0.1 tcp --proxy_name via-ssh --remote_port 6000
```

保持 SSH 会话，在网关执行 `curl -fsS http://127.0.0.1:6000/`。实际映射端口取自 `--remote_port`，`:80:` 是 SSH 转发声明的一部分。

**网关差异**　独立运行的 rfrps 支持 TCP、HTTP、HTTPS、TCPMUX 和 STCP 声明。frps v0.72.0 能读取带选项的公钥行，但会丢弃这些选项。rfrps 拒绝带选项的公钥和重复公钥。普通公钥行的注释作为用户标识。请使用专用密钥文件，保留系统 `authorized_keys` 中的限制。

省略 `privateKeyFile` 时，两种网关均可自动生成主机密钥，默认保存在工作目录的 `.autogen_ssh_key`。请持久化该文件，保持重启前后的主机指纹一致。

## VirtualNet

frp v0.72.0 将 VirtualNet 标为 **Alpha**，默认关闭。两者都以 Linux 和 macOS 为目标平台。rfrpc 当前只接受 `VirtualNet` 这一实验功能开关。在两台客户端启用 TUN，网关无需虚拟地址。选择与已有路由不冲突的网段，确保有 TUN 权限，并按 [STCP](#stcp-与-sudp) 准备服务密钥。

```toml
# Provider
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
# Visitor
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

在访问端测试能否连接 `10.83.0.1`。Linux TUN 已验证，macOS 尚未验证，Windows 客户端暂不支持。即使用虚拟 IPv6 地址，XTCP 直连仍需 IPv4。

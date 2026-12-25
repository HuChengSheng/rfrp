# rfrp

[English](https://github.com/HuChengSheng/rfrp/blob/main/README.md) · 简体中文 · [快速开始](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md#快速开始) · [安装](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md#安装) · [示例](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md) · [Docker](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md) · [配置参考](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md) · [兼容 frp](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md) · [Wiki](https://github.com/HuChengSheng/rfrp/wiki/中文首页)

**rfrp 是一款用 Rust 编写、兼容 frp 的高性能反向代理与内网穿透工具。**

在公网可达的网关上运行 `rfrps`，在内网应用旁运行 `rfrpc`。客户端主动连接网关，转发 TCP、UDP、HTTP 或 HTTPS 流量。内网主机无需公网 IP，也无需设置路由器端口映射。

[下载 v0.3.1](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1) · [单机演示脚本](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md#运行本机演示) · [升级说明](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#升级与回退)

## 核心特性

- **两条命令即用**：原生模式默认启用 TLS 1.3、自动证书与 Zstandard 自动压缩，首次运行自动生成并保存配置。
- **双向兼容 frp**　使用 `--mode frp`，可让 `rfrpc` 连接官方 `frps`，或让官方 `frpc` 连接 `rfrps`。兼容基准为 [frp v0.72.0](https://github.com/fatedier/frp/releases/tag/v0.72.0)。迁移前请查看[功能和行为差异](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md#替换前先核对)。
- **性能实测**　在 [v0.3.0 对比测试](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance_zh.md)中，关闭复用时 HTTP 短连接每秒请求数提升 **519.7%**，固定 1 Gbit/s TCP 下载时双端 CPU 占用降低 **49.6%**。
- **场景覆盖完整**：支持 TCP/UDP 转发、HTTP/HTTPS 域名路由、私有服务（PTCP/PUDP）、虚拟组网（VNET）、OpenSSH `ssh -R` 接入与内置 Web 仪表盘。

## 快速开始

假设你的公网服务器 IP 是 `203.0.113.10`（放通 TCP `7443` 隧道端口和 `6000` 业务端口），要把内网本机的 `8080` 端口映射出去：

### 1. 在公网服务器启动服务端

```sh
rfrps
```

首次运行会在当前目录生成 `rfrps.toml`，并在终端打印客户端连接所需的 **Connection Key** 和仪表盘密码（Docker 或后台运行时保存在 `.rfrps-bootstrap` 文件中）。请在私有目录中启动，安全保存凭据后删除临时文件。

### 2. 在内网机器启动客户端

将 `203.0.113.10` 换成你的服务器地址，按提示粘贴 **Connection Key**（输入时不回显）：

```sh
rfrpc -s 203.0.113.10 -m 6000:8080
```

连接成功后配置会自动保存为 `rfrpc.toml`，下次直接运行 `rfrpc` 即可恢复连接。想让服务器自动分配空闲端口，可使用 `-m 0:8080`，保持客户端运行，在同一目录另开终端用 `rfrpc st` 查看分配的端口号。

### 3. 访问与检查

现在访问 `http://203.0.113.10:6000/` 即可打开内网 `8080` 上的服务。在服务器上可随时查看在线状态：

```sh
rfrps status
rfrps proxies -p 6000
```

> 原生模式建议两端使用 **v0.3.1**。v0.2.0 和 v0.1.1 的原生协议与本版不互通。映射默认监听所有 IPv4 接口。[`allow_ports`](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#连接密钥与-tls) 只限制客户端能注册哪些端口。公开服务仍需独立的访问认证和必要的 HTTPS 保护。

## 常见用法速览

### 使用配置文件

手写配置时，只需生成一次共享密钥，例如 `(umask 077 && openssl rand -base64 32 > connection.key)`。将同一份 `connection.key` 安全地放在两端各自的配置文件旁。将 `203.0.113.10` 换成实际网关 IP 或域名。

**服务端 `rfrps.toml`**

```toml
schema_version = 1
listen = "0.0.0.0:7443"

[auth]
token_file = "connection.key"
allow_ports = ["6000"]
```

**客户端 `rfrpc.toml`**

```toml
schema_version = 1
server = "203.0.113.10:7443"

[auth]
token_file = "connection.key"

[[services]]
name = "web"
type = "tcp"          # 也可改为 "udp"
port = 6000
target = "127.0.0.1:8080"
```

启动命令：`rfrps -c rfrps.toml` 与 `rfrpc -c rfrpc.toml`。更多场景见[示例目录](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md)。

### 兼容官方 frp（`--mode frp`）

先核对现有配置的 TLS、认证和插件设置。保留 frp 配置格式，在要替换的一端或两端使用 `--mode frp`。

```sh
# 用 rfrpc 连接现有 frps
rfrpc --mode frp -c frpc.toml

# 用 rfrps 接收现有 frpc
rfrps --mode frp -c frps.toml
```

详见 [frp 兼容指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md)、[迁移前核对项](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md#替换前先核对)与[常见代理示例](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-examples_zh.md)。

## 安装

| 方式 | 入口与说明 |
|---|---|
| 预编译二进制 | [下载 v0.3.1 压缩包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1)（Linux / Windows / macOS / BSD / Android）· [平台选择与校验](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#选择压缩包) |
| Linux 软件包 | [DEB 与 RPM 安装包](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#deb-与-rpm) · [APT / DNF 签名软件源](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#签名软件源) |
| Docker | [服务端镜像 `huchengsheng/rfrps`](https://hub.docker.com/r/huchengsheng/rfrps) · [客户端镜像 `huchengsheng/rfrpc`](https://hub.docker.com/r/huchengsheng/rfrpc) · [Docker 与 Compose 指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md) |
| 源码编译 | `cargo build --locked --release --workspace --bins` · [完整编译说明](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#从源码构建) |

## 内置仪表盘

无配置首次运行 `rfrps` 会自动启用控制台。上面的手写最小配置默认关闭控制台，需要时添加 [`[web]`](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#管理页面与凭据) 并重启。在网关本机打开 [http://127.0.0.1:7500/](http://127.0.0.1:7500/)，使用控制台密码登录，即可查看客户端、映射、活动连接和网关本次启动以来的累计端口流量。下图使用兼容模式的示例数据。

![网关仪表盘概览](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/dashboard-zh.png)

<details>
<summary>展开查看：活动连接与累计端口流量截图</summary>

![活动连接列表](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/connections-zh.png)

![按端口累计的历史与实时流量](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/traffic-zh.png)

</details>

## 性能对比

在同一台 Linux amd64 主机上交替测试 **rfrp v0.3.0 原生模式**与 **frp v0.72.1** 的发布包。双方均启用 TLS 并按场景匹配复用设置。百分比为三轮配对差异的中位数。

- **HTTP 短连接每秒请求数**　关闭复用时提升 **519.7%**，开启复用时提升 **184.9%**。
- **固定 1 Gbit/s 的 TCP 下载**　网关与客户端合计少用 **49.6%** 的 CPU。
- **八路并发 TCP 下载吞吐测试**　开启复用时总吞吐提升 **41.4%**。

![rfrp 与 frp 性能对比图](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/performance-zh.svg)

[测试方法与完整数据](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance_zh.md) · [原始 CSV](https://github.com/HuChengSheng/rfrp/blob/main/docs/benchmark.csv) · [v0.3.1 更新日志](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1)

## 文档导航

| 主题 | 推荐阅读 |
|---|---|
| 安装、命令行与日常运维 | [安装与使用指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md)（快捷映射、systemd 后台运行、[热重载](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#运行中增加服务)、[备份](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#linux-离线备份)与[排障](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#常见问题)） |
| 配置示例与本机演示 | [场景示例索引](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md) · [带注释的 `rfrps.toml`](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrps.toml) · [带注释的 `rfrpc.toml`](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrpc.toml) |
| Docker 与 Compose | [Docker 部署指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md)（[单机体验](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md#单机演示)、[分机部署](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md#分机部署)、[UDP 映射](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md#udp-映射)） |
| 原生模式功能与字段 | [原生配置参考](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md)（[多账户](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#隧道账户)、[UDP](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#udp-端口映射)、[HTTP/HTTPS 路由](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#共享-http-和-https-端口)、[负载均衡](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#负载均衡与健康检查)、[私有服务](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#私有-tcp-和-udp)、[虚拟网络](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#虚拟网络)、[SSH 转发](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#ssh-反向转发)） |
| 对接或迁移官方 frp | [frp 兼容模式](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md) · [58 项兼容对照表](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md#frp-功能兼容对照表) · [frp 映射示例](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-examples_zh.md) · [frp 配置说明](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-settings_zh.md) |
| Rust 嵌入式开发 | [客户端 SDK](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README_zh.md)（[crates.io](https://crates.io/crates/rfrp-client/0.3.1)）· [服务端 SDK](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README_zh.md)（[crates.io](https://crates.io/crates/rfrp-server/0.3.1)） |

## 参与贡献、安全与许可证

- **问题反馈与贡献**：欢迎用中文或英文[提交 Issue](https://github.com/HuChengSheng/rfrp/issues/new/choose) 或 PR，详见[贡献指南](https://github.com/HuChengSheng/rfrp/blob/main/CONTRIBUTING_zh.md)与[社区行为准则](https://github.com/HuChengSheng/rfrp/blob/main/CODE_OF_CONDUCT.md#社区行为准则)。
- **安全漏洞报告**：请按[安全政策](https://github.com/HuChengSheng/rfrp/blob/main/SECURITY_zh.md)私密上报。
- **开源许可**：[MIT License](https://github.com/HuChengSheng/rfrp/blob/main/LICENSE)。

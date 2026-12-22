# rfrp

[English](https://github.com/HuChengSheng/rfrp/blob/main/README.md) · 简体中文 · [安装](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md#安装) · [快速开始](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md#快速开始) · [示例与演示](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md) · [Docker 部署](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md) · [配置参考](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md)

**rfrp 是一款使用 Rust 编写、兼容 frp 的高性能反向代理与内网穿透工具。**

[下载 v0.3.0](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.0) · [升级指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#升级与回退) · [运行本机演示](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md#运行本机演示)

在可达的网关上运行 `rfrps`，在内网主机上运行 `rfrpc`。客户端主动建立反向隧道，内网主机无需公网 IP 或路由器端口转发规则。你可以转发 TCP 和 UDP、按域名分流 HTTP 和 HTTPS，也可以只允许指定客户端访问私有服务。例如，把网关的 TCP 端口 `6000` 映射到笔记本上的 `127.0.0.1:8080`，让同事通过网关访问开发中的 Web 应用。

按照[快速开始](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md#快速开始)中的步骤启动时，rfrp 会以原生模式运行，自动启用 TLS 1.3，生成连接密钥，并在两端分别保存配置。通过命令行或内置仪表盘，你可以查看每个客户端的端口映射和每条映射下的活动连接。

如果你已经部署了 [frp](https://github.com/fatedier/frp)，可以使用 `--mode frp` 让 **rfrpc 连接 frps**，或让 **frpc 连接 rfrps**。兼容基准为 **frp v0.72.0**。详见[单端替换指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md)、[迁移前检查清单](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md#替换前先核对)和[功能兼容对照表](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md#frp-功能兼容对照表)。

## 与 frp 的性能对比

**HTTP 短连接每秒请求数提升 519.7%**（关闭隧道复用），**开启复用时提升 184.9%**。在 1 Gbit/s 的 TCP 下载负载下，网关与客户端合计 **少用 49.6% 的 CPU**。

![rfrp 与 frp 的横向柱状图。TCP 八路并发下载吞吐提升 41.4%，短连接首字节 P99 降低 56.9%，每 MiB 日志的隧道流量减少 47.1%。](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/performance-zh.svg)

使用 **rfrp v0.3.0 原生模式**和 **frp v0.72.1** 的 Linux amd64 正式发布包。双方启用 TLS，逐项匹配复用设置。在同一台 Docker 主机上交替测试三轮，百分比为每轮相对变化的中位数。[测试方法、完整对比与程序哈希](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance_zh.md) · [逐轮数据（CSV）](https://github.com/HuChengSheng/rfrp/blob/main/docs/benchmark.csv)

## v0.3.0 主要改进

同一客户端可以为不同服务[单独选择复用或独立连接](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#tcp-多路复用)。HTTP 请求可复用空闲上游连接，网关仍按每次请求匹配路由。客户端会根据负载自动调整预热连接数量。[查看发布说明](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.0)

## 仪表盘

在网关主机上用浏览器打开 [127.0.0.1:7500](http://127.0.0.1:7500/)。选择客户端即可查看其端口映射，再选择一条映射即可查看相关的活动连接。仅在仪表盘和运维监控页每 5 秒刷新，其余页面按需刷新。管理页还可查看[端口流量和发布版本](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#查看运行状态)。

下图使用兼容模式的演示数据，展示 5 个在线客户端、50 条映射和 186 条活动连接。点击映射分布中的类型即可筛选对应服务。

![网关仪表盘展示 TCP、HTTPS、HTTP、UDP、STCP 和 XTCP 映射，最近 15 分钟的连接趋势，以及客户端和事件记录。](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/dashboard-zh.png)

<details>
<summary>查看活动连接、协议类型、入口端口和双向流量</summary>

![活动连接示例，包含访问地址、端口、类型、所属客户端、上下行流量和建立时间。](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/connections-zh.png)

</details>

<details>
<summary>查看连接结束后的端口流量</summary>

**端口流量**累计网关本次启动以来的用量，包含已结束的连接。示例中 UDP 5353 已无活动连接，仍可查看 26.1 MiB 的累计流量。

![网关按端口和协议统计活动连接、已结束连接、上行与下行流量](https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/assets/traffic-zh.png)

</details>

## 安装

| 部署方式 | 使用入口 |
|---|---|
| 下载可执行文件 | [v0.3.0 压缩包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.0) · [选择平台和 CPU 架构、校验 SHA-256](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#选择压缩包) |
| Linux 软件包 | [DEB 与 RPM](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#deb-与-rpm) · [APT 与 DNF 签名软件源](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#签名软件源) |
| Docker | [网关镜像](https://hub.docker.com/r/huchengsheng/rfrps) · [客户端镜像](https://hub.docker.com/r/huchengsheng/rfrpc) · [Compose 单机体验与分机部署](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md) |
| 从源码编译 | [Cargo、Make 与 Docker 构建](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#从源码构建) |

## 快速开始

**原生模式请两端都使用 v0.3.0。** v0.2.0 和 v0.1.1 的原生协议与 v0.3.0 不兼容，已有部署请[同时升级网关和全部客户端](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#升级与回退)。想先试用原生 UDP、具名授权和 Store 在线增删映射，可运行[本机 TCP 与 UDP 演示](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md#运行本机演示)。

在网关上安装 `rfrps`，在内网主机上安装 `rfrpc`，并分别加入 `PATH`。在两端各选一个仅自己可读写的空目录。想先在一台电脑上试用，可以运行[自带 HTTP 服务的 Docker Compose 示例](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md#单机演示)。

### 1. 启动网关

确保客户端可以访问网关的 TCP 端口 7443，然后在网关主机上运行以下命令。

```sh
rfrps
```

首次启动时，`rfrps` 会生成 `rfrps.toml`。请通过可信渠道将连接密钥（**Connection Key**）传给客户端，并在网关上单独保管仪表盘登录密码。如果在 Docker 中或以非交互方式启动 `rfrps`，请从访问权限受限的 `.rfrps-bootstrap` 文件中读取这两项凭据。

### 2. 映射本地服务

网关默认在 **所有 IPv4 接口** 上监听映射端口。任何能访问网关 6000 端口的人都能连接到该服务。连接密钥用于验证隧道客户端的身份。对外开放前，请为应用配置访问控制，并按需[限制映射范围](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#网关)。

将 `192.168.1.3` 替换为网关地址，在应用所在的主机上运行以下命令。按提示输入连接密钥，输入时终端不会回显。

```sh
rfrpc -s 192.168.1.3 -m 6000:8080
```

首次注册成功后，`rfrpc` 会将配置保存到 `rfrpc.toml`。下次在各自的原工作目录中运行 `rfrps` 和 `rfrpc` 即可恢复连接。

可以用 `-m 0:8080` 让网关[自动分配端口](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#自动分配端口)。运行 `rfrpc st` 查看实际端口，用它替换下文的 6000。

### 3. 验证连接

如果本地应用提供 HTTP 服务，请将 `http://192.168.1.3:6000/` 中的示例 IP 替换为实际的网关地址，再从另一台主机访问该网址。在网关主机上运行以下命令，查看网关状态、端口映射和活动连接。

```sh
rfrps status
rfrps proxies -p 6000
rfrps conn -p 6000 -j
```

原生客户端默认启用 [Zstandard 自动压缩](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#压缩)。在 `rfrpc.toml` 的服务条目中设置 `compression = "off"` 即可关闭。运行 `rfrps client --comp` 可查看各映射的策略。

## 详细文档

| 需求 | 文档 |
|---|---|
| 按场景选择配置或在本机跑通转发 | [示例索引](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/README_zh.md) · [TCP 与 UDP 演示脚本](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/dual/demo.py) |
| 端口映射、热更新、systemd 服务与故障排查 | [使用指南与命令行](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md) |
| 从带英文注释的配置起步 | [网关 rfrps.toml](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrps.toml) · [客户端 rfrpc.toml](https://github.com/HuChengSheng/rfrp/blob/main/docs/examples/rfrpc.toml) · [运行示例](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#运行示例) |
| 配置 TLS、凭据、端口范围、压缩与管理页面 | [原生配置参考](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md) |
| 为各客户端分别配置凭据和端口 | [隧道账户](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#隧道账户) · [同一网关混用 Token 与 mTLS](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#token-与-mtls-混合示例) |
| 转发 UDP、同号 TCP 和 UDP | [原生 UDP 映射](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#udp-端口映射) · [Docker 端口](https://github.com/HuChengSheng/rfrp/blob/main/docs/docker_zh.md#udp-映射) |
| 按域名和路径共享端口，透传或解密 HTTPS | [原生 HTTP 和 HTTPS](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#共享-http-和-https-端口) |
| 按 CONNECT 目标分流或限制流量 | [共享 TCP 入口](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#共享-tcp-入口) · [带宽限制](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#带宽限制) |
| 分配后端流量、探测故障和传递真实来源地址 | [负载均衡与健康检查](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#负载均衡与健康检查) · [PROXY 协议](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#向后端传递来源地址) |
| 仅让授权设备访问内网 TCP 或 UDP 服务，网关不开放业务端口 | [原生 PTCP 和 PUDP](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#私有-tcp-和-udp) |
| 连接虚拟主机或使用现有 SSH 客户端 | [虚拟网络](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#虚拟网络) · [SSH 反向转发](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#ssh-反向转发) |
| 查看配额和在线修改映射 | [网关 API](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#网关只读-api) · [Store](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#持久化动态映射) · [配置重载](https://github.com/HuChengSheng/rfrp/blob/main/docs/configuration_zh.md#重载) |
| 停机维护 | [排空客户端](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#排空与停止客户端) · [备份与恢复](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#linux-离线备份) · [版本回退](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#升级与回退) |
| 接入现有 frp 部署，使用 UDP、HTTP、STCP 和 XTCP | [frp 兼容模式](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp_zh.md) · [混合部署配置示例](https://github.com/HuChengSheng/rfrp/blob/main/docs/frp-examples_zh.md) |
| 对照吞吐、延迟、CPU 和内存 | [性能说明](https://github.com/HuChengSheng/rfrp/blob/main/docs/performance_zh.md) · [CSV 数据](https://github.com/HuChengSheng/rfrp/blob/main/docs/benchmark.csv) |
| 在 Rust 应用中嵌入客户端或网关 | [客户端 SDK 与示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/client/README_zh.md) · [服务端 SDK 与示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.0/sdk/rust/server/README_zh.md) · [rfrp-client 0.3.0](https://crates.io/crates/rfrp-client/0.3.0) · [rfrp-server 0.3.0](https://crates.io/crates/rfrp-server/0.3.0) |

## 参与贡献

欢迎用中文或英文[报告缺陷、提出功能建议或咨询使用问题](https://github.com/HuChengSheng/rfrp/issues/new/choose)。提交 PR 前可参考[贡献指南](https://github.com/HuChengSheng/rfrp/blob/main/CONTRIBUTING_zh.md)和[社区行为准则](https://github.com/HuChengSheng/rfrp/blob/main/CODE_OF_CONDUCT.md#社区行为准则)。

## 安全

请参阅[安全政策](https://github.com/HuChengSheng/rfrp/blob/main/SECURITY_zh.md)，了解受支持的版本和私下报告漏洞的方式。

## 许可证

rfrp 使用 [MIT 许可证](https://github.com/HuChengSheng/rfrp/blob/main/LICENSE)。

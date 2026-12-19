# rfrp

[English](README.md) · 简体中文 · [安装](#安装) · [快速开始](#快速开始) · [示例与演示](docs/examples/README_zh.md) · [Docker 部署](docs/docker_zh.md) · [配置参考](docs/configuration_zh.md)

**rfrp 是一款使用 Rust 编写、兼容 frp 的高性能反向代理与内网穿透工具。**

在可达的网关上运行 `rfrps`，在内网主机上运行 `rfrpc`。客户端主动建立反向隧道，无需公网 IP 或在路由器上设置端口转发。例如，你可以把网关的 TCP 端口 `6000` 映射到笔记本上的 `127.0.0.1:8080`，让同事通过网关访问开发中的 Web 应用。

按照[快速开始](#快速开始)中的步骤启动时，rfrp 会以原生模式运行，自动启用 TLS 1.3，生成连接密钥，并在两端分别保存配置。通过命令行或内置仪表盘，你可以查看每个客户端的端口映射和每条映射下的活动连接。

如果你已经部署了 [frp](https://github.com/fatedier/frp)，可以使用 `--mode frp` 让 **rfrpc 连接 frps**，或让 **frpc 连接 rfrps**。兼容基准为 **frp v0.72.0**。详见 [frp 兼容模式指南](docs/frp_zh.md)、[功能兼容对照表](docs/frp_zh.md#frp-功能兼容对照表)和 [frp 使用说明（英文）](docs/upstream/frp-v0.72.0.md)。

## 与 frp 的性能对比

开启 TCP 复用时，rfrp 通过 8 条并发流传输随机数据的双向吞吐量比 frp **高 50.6%**。在每次请求都新建 TCP 连接的测试中，rfrp 每秒处理的请求数比 frp **多 25.0%**。在相同的 1 Gbit/s 负载下，按客户端和网关的合计值计算，rfrp 比 frp **少用 24.6% 的 CPU 资源和 34.6% 的常驻内存**。

![开启复用时，8 流随机数据和 Snappy 日志吞吐分别提高 50.6% 和 144.8%，短连接首字节 P99 降低 19.7%。](docs/assets/throughput-zh.svg)

本次测试对比了以 frp 兼容模式运行的 rfrp 0.1.0 开发版和 frp v0.72.0。双方均启用 TLS，并使用 frp v2 线路协议。负载生成器和源站运行在同一台 Linux Docker 主机的不同容器中。详见[测试方法与复用开关对比](docs/performance_zh.md)和[全部 120 条实测记录](docs/tcp-results.csv)。

## 仪表盘

在网关主机上用浏览器打开 [127.0.0.1:7500](http://127.0.0.1:7500/)。选择客户端即可查看其端口映射，再选择一条映射即可查看相关的活动连接。当前源码仅在仪表盘和运维监控页每 5 秒刷新，其余页面按需刷新。管理页还可查看[端口流量和发布版本](docs/configuration_zh.md#管理页面与凭据)。

下图来自当前源码的控制台，使用兼容模式的演示数据，展示 5 个在线客户端、50 条映射和 186 条活动连接。点击映射分布中的类型即可筛选对应服务。

![网关仪表盘展示 TCP、HTTPS、HTTP、UDP、STCP 和 XTCP 映射，最近 15 分钟的连接趋势，以及客户端和事件记录。](docs/assets/dashboard-zh.png)

<details>
<summary>查看活动连接、协议类型、入口端口和双向流量</summary>

![活动连接示例，包含访问地址、端口、类型、所属客户端、上下行流量和建立时间。](docs/assets/connections-zh.png)

</details>

<details>
<summary>查看连接结束后的端口流量</summary>

**端口流量**累计网关本次启动以来的用量，包含已结束的连接。示例中 UDP 5353 已无活动连接，仍可查看 26.1 MiB 的累计流量。

![网关按端口和协议统计活动连接、已结束连接、上行与下行流量](docs/assets/traffic-zh.png)

</details>

## 安装

| 部署方式 | 使用入口 |
|---|---|
| 下载可执行文件 | [GitHub Releases](https://github.com/HuChengSheng/rfrp/releases/latest) · [选择平台和 CPU 架构、校验 SHA-256](docs/usage_zh.md#选择压缩包) |
| Linux 软件包 | [DEB 与 RPM](docs/usage_zh.md#deb-与-rpm) · [APT 与 DNF 签名软件源](docs/usage_zh.md#签名软件源) |
| Docker | [网关镜像](https://hub.docker.com/r/huchengsheng/rfrps) · [客户端镜像](https://hub.docker.com/r/huchengsheng/rfrpc) · [Compose 单机体验与分机部署](docs/docker_zh.md) |
| 从源码编译 | [Cargo、Make 与 Docker 构建](docs/usage_zh.md#从源码构建) |

## 快速开始

**先选好两端版本。** 下面的 TCP 示例可使用两端 v0.1.1，也可使用同一份当前源码构建的两端程序。这两个版本的原生协议不能混用。要体验原生 UDP、具名授权和 Store 在线增删映射，请[构建两端程序](docs/usage_zh.md#从源码构建)，然后运行[本机 TCP 与 UDP 演示](docs/examples/README_zh.md#运行本机演示)。

在网关上安装 `rfrps`，在内网主机上安装 `rfrpc`，并分别加入 `PATH`。在两端各选一个仅自己可读写的空目录。想先在一台电脑上试用，可以运行[自带 HTTP 服务的 Docker Compose 示例](docs/docker_zh.md#单机演示)。

### 1. 启动网关

确保客户端可以访问网关的 TCP 端口 7443，然后在网关主机上运行以下命令。

```sh
rfrps
```

首次启动时，`rfrps` 会生成 `rfrps.toml`。请通过可信渠道将连接密钥（**Connection Key**）传给客户端，并在网关上单独保管仪表盘登录密码。如果在 Docker 中或以非交互方式启动 `rfrps`，请从访问权限受限的 `.rfrps-bootstrap` 文件中读取这两项凭据。

### 2. 映射本地服务

网关默认在 **所有 IPv4 接口** 上监听映射端口。任何能访问网关 6000 端口的人都能连接到该服务。连接密钥用于验证隧道客户端的身份。对外开放前，请为应用配置访问控制，并按需[限制映射范围](docs/configuration_zh.md#网关)。

将 `192.168.1.3` 替换为网关地址，在应用所在的主机上运行以下命令。按提示输入连接密钥，输入时终端不会回显。

```sh
rfrpc -s 192.168.1.3 -m 6000:8080
```

首次注册成功后，`rfrpc` 会将配置保存到 `rfrpc.toml`。下次在各自的原工作目录中运行 `rfrps` 和 `rfrpc` 即可恢复连接。

两端均使用当前源码构建时，可以用 `-m 0:8080` 让网关[自动分配端口](docs/configuration_zh.md#自动分配端口)。运行 `rfrpc st` 查看实际端口，用它替换下文的 6000。

### 3. 验证连接

如果本地应用提供 HTTP 服务，请将 `http://192.168.1.3:6000/` 中的示例 IP 替换为实际的网关地址，再从另一台主机访问该网址。在网关主机上运行以下命令，查看网关状态、端口映射和活动连接。

```sh
rfrps status
rfrps proxies -p 6000
rfrps conn -p 6000 -j
```

使用当前源码构建时，原生客户端默认启用 [Zstandard 自动压缩](docs/configuration_zh.md#压缩)。在 `rfrpc.toml` 的服务条目中设置 `compression = "off"` 即可关闭。运行 `rfrps client --comp` 可查看各映射的策略。使用 v0.1.1 时，请[同时升级原生网关和客户端](docs/usage_zh.md#升级与回退)。

## 详细文档

| 需求 | 文档 |
|---|---|
| 按场景选择配置或在本机跑通转发 | [示例索引](docs/examples/README_zh.md) · [TCP 与 UDP 演示脚本](docs/examples/dual/demo.py) |
| 端口映射、热更新、systemd 服务与故障排查 | [使用指南与命令行](docs/usage_zh.md) |
| 从带英文注释的配置起步 | [网关 rfrps.toml](docs/examples/rfrps.toml) · [客户端 rfrpc.toml](docs/examples/rfrpc.toml) · [运行示例](docs/configuration_zh.md#运行示例) |
| 配置 TLS、凭据、端口范围、压缩与管理页面 | [原生配置参考](docs/configuration_zh.md) |
| 为各客户端分别配置凭据和端口 | [隧道账户](docs/configuration_zh.md#隧道账户) · [同一网关混用 Token 与 mTLS](docs/configuration_zh.md#token-与-mtls-混合示例) |
| 使用当前源码转发 UDP、同号 TCP 和 UDP | [原生 UDP 映射](docs/configuration_zh.md#udp-端口映射) · [Docker 端口](docs/docker_zh.md#udp-映射) |
| 使用当前源码按域名和路径共享端口，透传或解密 HTTPS | [原生 HTTP 和 HTTPS](docs/configuration_zh.md#共享-http-和-https-端口) |
| 使用当前源码按 CONNECT 目标分流或限制流量 | [共享 TCP 入口](docs/configuration_zh.md#共享-tcp-入口) · [带宽限制](docs/configuration_zh.md#带宽限制) |
| 分配后端流量、探测故障和传递真实来源地址 | [负载均衡与健康检查](docs/configuration_zh.md#负载均衡与健康检查) · [PROXY 协议](docs/configuration_zh.md#向后端传递来源地址) |
| 仅让授权设备访问内网 TCP 或 UDP 服务，网关不开放业务端口 | [原生 PTCP 和 PUDP](docs/configuration_zh.md#私有-tcp-和-udp) |
| 连接虚拟主机或使用现有 SSH 客户端 | [虚拟网络](docs/configuration_zh.md#虚拟网络) · [SSH 反向转发](docs/configuration_zh.md#ssh-反向转发) |
| 查看配额和在线修改映射 | [网关 API](docs/usage_zh.md#网关只读-api) · [Store](docs/configuration_zh.md#持久化动态映射) · [配置重载](docs/configuration_zh.md#重载) |
| 停机维护 | [排空客户端](docs/usage_zh.md#排空与停止客户端) · [备份与恢复](docs/usage_zh.md#linux-离线备份) · [版本回退](docs/usage_zh.md#升级与回退) |
| 接入现有 frp 部署，使用 UDP、HTTP、STCP 和 XTCP | [frp 兼容模式](docs/frp_zh.md) · [上游用法示例](docs/upstream/frp-v0.72.0.md) |
| 对照吞吐、延迟、CPU 和内存 | [性能说明](docs/performance_zh.md) · [CSV 数据](docs/tcp-results.csv) |
| 在 Rust 应用中嵌入客户端或网关 | [客户端 SDK 与示例](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README_zh.md) · [服务端 SDK 与示例](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/server/README_zh.md) · [rfrp-client](https://crates.io/crates/rfrp-client) · [rfrp-server](https://crates.io/crates/rfrp-server) |

## 许可证

rfrp 使用 [MIT 许可证](LICENSE)。随附的 frp 使用说明保留其 [Apache 2.0 许可证](docs/upstream/LICENSE)。

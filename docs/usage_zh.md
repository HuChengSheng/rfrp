# 安装与使用 rfrp

[中文首页](../README_zh.md) · [English](usage.md) · [配置参考](configuration_zh.md) · [Docker](docker_zh.md) · [frp 兼容模式](frp_zh.md)

## 安装

在**网关安装 `rfrps`**，在**内网主机安装 `rfrpc`**。访问者使用浏览器等普通应用连接网关。内网主机主动建立隧道，默认需要能访问网关的 TCP 7443。网关只需放通预期访问的业务端口。

| 部署环境 | 选择方式 |
|---|---|
| Linux、Windows、macOS、BSD 或 Android | [v0.1.1 压缩包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.1.1) · [所有版本](https://github.com/HuChengSheng/rfrp/releases) |
| Debian 12 或 Rocky Linux 9，x86_64 | [签名 APT、DNF 软件源](#签名软件源)或[独立安装包](#deb-与-rpm) |
| 容器 | [Docker Hub、GHCR 与 Compose](docker_zh.md) |
| 自行编译 | [从源码构建](#从源码构建) |

### 选择压缩包

以下命令固定使用 **v0.1.1**。Unix 系统可运行 `uname -s` 和 `uname -m`。`x86_64` 选择 `amd64`，`aarch64` 和 Apple 芯片选择 `arm64`。Windows 压缩包为 ZIP，其他平台为 tar.gz。每个压缩包都包含两端程序，Linux 包额外提供 `rfrp-backup`。

| 系统 | 架构后缀 |
|---|---|
| Linux | `amd64`, `arm64`, `arm`, `arm_hf`, `riscv64`, `loong64`, `mips_hf`, `mipsle_hf`, `mips64`, `mips64le` |
| Windows | `amd64`, `arm64` |
| macOS (`darwin`) | `arm64`, `amd64` |
| FreeBSD, OpenBSD | `amd64`, `arm64` |
| Android 9 及以上 | `arm64`（命令行程序） |

Linux 版本依赖 glibc 和 libgcc。ARMv5TE 软浮点选 `arm`，ARMv7 硬浮点选 `arm_hf`。32 位 MIPS 需要硬浮点。使用 musl 或较老 glibc 的系统可选择[容器](docker_zh.md)或在目标环境编译。

**Linux 和 macOS。** 在新下载目录下执行，将 `platform` 改为对应的系统和架构。以下命令先根据发布的 SHA-256 清单核对文件，再解压。按主机角色安装所需程序。

```sh
(
  set -eu
  version=0.1.1
  platform=linux_amd64  # e.g. linux_arm64 or darwin_arm64
  base="https://github.com/HuChengSheng/rfrp/releases/download/v$version"
  dir="rfrp_${version}_$platform"
  curl -fsSLO "$base/$dir.tar.gz"
  curl -fsSLO "$base/rfrp_sha256_checksums.txt"
  awk -v file="$dir.tar.gz" '$2 == file {print; n++} END {exit n != 1}' rfrp_sha256_checksums.txt > selected.sha256
  if command -v sha256sum >/dev/null; then
    sha256sum -c selected.sha256
  else
    shasum -a 256 -c selected.sha256
  fi
  tar -xzf "$dir.tar.gz"
  # On the private host. Use rfrps instead on the gateway.
  sudo install -m 0755 "$dir/rfrpc" /usr/local/bin/rfrpc
  rfrpc --version
)
```

**Windows PowerShell。** 在新目录下执行。ARM 设备选择 `windows_arm64`。解压后使用 `.\rfrps.exe` 或 `.\rfrpc.exe`，也可以将解压目录加入用户 PATH。

```powershell
$base = "https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1"
$dir = "rfrp_0.1.1_windows_amd64"
Invoke-WebRequest "$base/$dir.zip" -OutFile "$dir.zip"
Invoke-WebRequest "$base/rfrp_sha256_checksums.txt" -OutFile "checksums.txt"
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath "$dir.zip").Hash.ToLowerInvariant()
if (-not ([IO.File]::ReadAllLines("$PWD/checksums.txt") -contains "$hash  $dir.zip")) { throw "SHA-256 mismatch" }
Expand-Archive -LiteralPath "$dir.zip" -DestinationPath .
Set-Location -LiteralPath $dir
.\rfrpc.exe --version
```

### DEB 与 RPM

按主机角色选择一个包。下面的文件适用于 **x86_64**。安装前核对 [SHA-256 清单](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrp_sha256_checksums.txt)。希望通过软件源验签和升级时，可直接[配置软件源](#签名软件源)。

| 系统 | 客户端 | 网关 |
|---|---|---|
| Debian 12 | [rfrpc.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrpc_0.1.1-1_amd64.deb) | [rfrps.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrps_0.1.1-1_amd64.deb) |
| Rocky Linux 9 | [rfrpc.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrpc-0.1.1-1.el9.x86_64.rpm) | [rfrps.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.1.1/rfrps-0.1.1-1.el9.x86_64.rpm) |

```sh
# Debian 12. Choose the role for this host.
sudo apt install ./rfrpc_0.1.1-1_amd64.deb
sudo apt install ./rfrps_0.1.1-1_amd64.deb

# Rocky Linux 9. Choose the role for this host.
sudo dnf install ./rfrpc-0.1.1-1.el9.x86_64.rpm
sudo dnf install ./rfrps-0.1.1-1.el9.x86_64.rpm
```

每个包都包含 `rfrp-backup`，两个角色可以共存。安装不会自动启动服务或创建凭据。下一步请看[首次启动](#首次启动)。

### 从源码构建

为复现发布版，请使用对应标签和 `Cargo.lock`。准备 Git、Rust 与 Cargo（已验证 1.97.1）、C/C++ 工具链、CMake 和 Perl。Debian 12 可安装 `build-essential cmake perl pkg-config` 等本地构建工具。常规编译直接使用仓库里已有的仪表盘资源。

```sh
git clone --branch v0.1.1 --depth 1 https://github.com/HuChengSheng/rfrp.git
cd rfrp
cargo build --locked --release --bin rfrps --bin rfrpc
./target/release/rfrps --version
./target/release/rfrpc --version
# Linux only, if you need the offline backup tool
cargo build --locked --release --bin rfrp-backup
```

Windows 程序位于 `target\release`，带 `.exe` 后缀。也可以使用 GNU Make 执行 `make release` 构建工作区程序。修改 Vue 控制台后，使用 Docker 执行 `make web`，再重新编译网关。宿主机没有 Rust 时，可在仓库根目录使用 Docker 导出 Linux 程序。

```sh
docker build --target binaries --output type=local,dest=./out .
./out/rfrps --version
```

导出的 Linux 程序需要在匹配的 Linux 系统上运行。[Docker 部署指南](docker_zh.md)还提供了两端镜像的构建与运行方式。

### Docker

```sh
docker pull huchengsheng/rfrps:0.1.1
docker pull huchengsheng/rfrpc:0.1.1
```

[单机 Compose 演示](docker_zh.md#单机演示)包含测试 HTTP 后端和密钥自动生成。[分机部署](docker_zh.md#分机部署)分别说明公网网关与内网客户端的配置。

## 签名软件源

[软件源首页](https://huchengsheng.github.io/rfrp/)提供最新稳定版。先安装 curl、GnuPG 和 CA 证书，再下载公钥，核对**完整指纹** `D6CD 8E87 06D0 6A86 A64C 725B D13C C525 645B 23AD`。若指纹不一致，请停止安装。

```sh
curl -fsSLo rfrp.asc https://huchengsheng.github.io/rfrp/rfrp.asc
gpg --show-keys --fingerprint rfrp.asc
```

### Debian 12 amd64

```sh
sudo install -D -m 0644 rfrp.asc /etc/apt/keyrings/rfrp.asc
echo 'deb [arch=amd64 signed-by=/etc/apt/keyrings/rfrp.asc] https://huchengsheng.github.io/rfrp/apt bookworm main' | sudo tee /etc/apt/sources.list.d/rfrp.list
sudo apt update
sudo apt install rfrpc
```

### Rocky Linux 9 x86_64

```sh
sudo install -D -m 0644 rfrp.asc /etc/pki/rpm-gpg/RPM-GPG-KEY-rfrp
sudo tee /etc/yum.repos.d/rfrp.repo >/dev/null <<'EOF'
[rfrp]
name=rfrp stable
baseurl=https://huchengsheng.github.io/rfrp/rpm/el9/x86_64/
enabled=1
includepkgs=rfrpc,rfrps
gpgcheck=1
repo_gpgcheck=1
gpgkey=file:///etc/pki/rpm-gpg/RPM-GPG-KEY-rfrp
EOF
sudo dnf install rfrpc
```

安装网关时将 `rfrpc` 换成 `rfrps`。DNF 可能分别提示导入软件包和元数据的验证密钥，两次均需核对。APT 通过签名索引和包摘要验证内容。DNF 验证元数据和每个 RPM 的签名。软件源中的 RPM 增加了签名，因此其摘要与 GitHub 直接下载的原包不同。

升级前请备份配置和密钥。使用软件源安装的客户端可执行 `sudo apt update && sudo apt install --only-upgrade rfrpc` 或 `sudo dnf upgrade rfrpc`。升级网关时请替换为 `rfrps`。在维护窗口重启相应程序并检查运行状态。

## 首次启动

两端各自使用一个可写的私有工作目录，重启时继续使用原目录。可以按下方交互式步骤操作，也可以使用[带注释的配置示例](configuration_zh.md#运行示例)。

```sh
# Gateway host. The first run creates rfrps.toml and prints credentials on a terminal.
mkdir -m 700 gateway && cd gateway
rfrps
```

网关会为客户端生成**连接密钥**，另为仪表盘生成独立的**登录密码**。非交互启动时请在私有终端中从 `.rfrps-bootstrap` 领取。安全保存凭据后移除这个临时文件，保留 `rfrps.toml`。首次运行 `rfrps --no-web` 可跳过管理页初始化。

分发密钥前请检查 `proxy_bind` 和 `auth.allow_ports`。自动配置默认在所有 IPv4 接口监听映射端口。可在已有 `[auth]` 表中将授权改为 `allow_ports = ["6000"]`，将注册限制在示例端口。修改后先校验再重启。业务应用需单独认证。

**具名授权**　需要分别限制客户端端口时，配置[独立的隧道账户](configuration_zh.md#隧道账户)。自动 TLS 下运行 `rfrpc -s 192.168.1.3 --user office -m 6000:8080` 并输入 office 的密钥。用 `rfrps usr office` 查看允许的端口。只向该客户端提供 office 的密钥。

```sh
# Private host. Replace the gateway address and enter only the Connection Key.
mkdir -m 700 client && cd client
rfrpc -s 192.168.1.3 -m 6000:8080
```

首次注册成功后生成 `rfrpc.toml`。下次在原目录直接运行 `rfrpc`。目标为 HTTP 服务时，在允许访问的主机上请求 `http://192.168.1.3:6000/`，将 IP 换成实际网关地址。两端的启动参数 `--workers` 取值 `1`–`64` 或 `auto`，默认 1，放在其他启动参数之前，例如 `rfrpc --workers 2 -c rfrpc.toml`。

## 映射 TCP 端口

在新的工作目录中选择一条命令。四条命令依次演示同端口映射、不同端口映射、多服务映射和临时运行。

```sh
rfrpc -s 192.168.1.3 -l 8080
rfrpc -s 192.168.1.3 -r 6000 -l 8080
rfrpc -s 192.168.1.3:7443 -m 6000:8080 -m 6001:192.168.1.100:8081
rfrpc -s 192.168.1.3 -m 6000:8080 --no-save
```

| 参数 | 说明 |
|---|---|
| `-s, --server` | 网关主机名或地址，可带端口。IPv6 地址使用方括号。 |
| `-P, --server-port` | 也可以单独指定控制端口，默认 7443。 |
| `-m, --map` | 格式为 `远程端口:本地端口` 或 `远程端口:目标主机:本地端口`，可重复，允许添加 `/tcp` 或 `/udp` 后缀。 |
| `-l, --local-port` · `-r, --remote-port` · `-i, --local-ip` | 单服务映射可使用这组参数代替 `-m`。远程端口默认与本地相同，后端地址默认 `127.0.0.1`。 |
| `-n, --name` | 单条映射的名称，默认 `tcp-<远程端口>` 或 `udp-<远程端口>`。自动分配时默认名称形如 `tcp-auto-8080`。 |
| `--user` | 使用 Token 接入的隧道账户。首次成功接入时保存到 `auth.name`。每套凭据单独配置。 |
| `-p, --protocol` | 默认 TCP。两端使用当前源码时可指定 `-p udp`。单条 `-m` 的后缀优先。 |
| `--key-file` · `--key-stdin` | 无人值守时二选一。文件方式保存路径引用，标准输入方式读取一行密钥。 |
| `--save` · `--no-save` | 明确追加到已有 TOML，或仅临时运行。 |

首次成功连接后会保存配置，除非指定 `--no-save`。已有配置时，快捷参数仅替换本次运行的映射列表。例如先停止客户端，再用 `rfrpc -m 6001:8081 --save` 向已有列表追加一条映射。替换或移除现有条目时直接编辑文件。换网关地址时需要重新提供凭据。

### 申请空闲的网关端口

两端均需使用当前源码构建。只把远程端口填为 `0`。单个 TCP 服务也可以写成 `-r 0 -l 8080`。

```sh
# Ask for independent TCP and UDP ports and keep the local targets fixed.
rfrpc -s 192.168.1.3 -m 0:8080 -m 0:5353/udp
# In a second terminal in the same directory, read the PORT column.
rfrpc st
```

保存的配置保留 `":0"`，以便客户端下次启动时重新申请。重连后请确认实际端口。使用 Docker 时，将[自动分配范围](configuration_zh.md#自动分配端口)限定在宿主机已发布的端口内。

### 同时映射 TCP 和 UDP

两端均需使用当前源码构建。v0.1.1 用户请使用 [frp 模式](frp_zh.md)。以下示例把网关 TCP 和 UDP 的 6000 端口分别映射到同一台后端的 5000 端口。

```sh
rfrpc -s 192.168.1.3 -m 6000:192.168.1.50:5000/tcp -m 6000:192.168.1.50:5000/udp
rfrpc status -t udp -j
```

## 查看运行状态

当前源码还支持 OpenSSH 客户端发起的 [SSH 反向转发](configuration_zh.md#ssh-反向转发)。在网关启用 SSH 监听后，用 `rfrps help ssh`、`rfrps ssh` 和 `rfrps ts -T ssh` 查看用法、公钥指纹和在线会话。

[网关控制台](http://127.0.0.1:7500/) 使用初始化时生成的控制台密码。Connection Key 仅用于客户端连接。详见[登录与会话配置](configuration_zh.md#管理页面与凭据)。

![网关控制台登录页](assets/sign-in-zh.png)

在网关上使用启动服务的操作系统用户执行管理命令。关闭 Web 页面后仍可通过本机管理通道查询。

```sh
rfrps status
rfrps get clients -o json
rfrps proxies -p 6000
rfrps conn -p 6000 -j
rfrps ev -j
rfrps info -j
rfrps help get connections
```

`rfrps conn` 只显示活动连接。查看时短 HTTP 请求可能已经结束。用 `rfrps ev` 查看最近的注册和断开记录。仪表盘默认展示运行概况，自动选择浏览器语言，未匹配时使用英语。沿**客户端 → 端口映射 → 连接**查看活动流量的归属。

在内网主机的客户端目录执行 `rfrpc info -j` 或 `rfrpc status`，自定义路径用 `-c FILE` 指定。通过 `rfrpc help map` 查看快捷参数。

两端使用当前源码构建时，可运行 `rfrpc st -H` 查看[网关路由健康状态](configuration_zh.md#从客户端查看路由健康状态)，或用 `rfrpc st web -H -j` 查询单个服务的 JSON 结果。

使用当前源码构建时，运行 `rfrps ts` 查看各客户端的 TLS 和 [TCP 多路复用](configuration_zh.md#tcp-多路复用)状态。`rfrps ts -j` 返回 JSON，`rfrps help ts` 显示筛选参数。

当前版本可按映射和活动连接查看[原生压缩策略](configuration_zh.md#压缩)。将 `studio` 换成客户端标识。

```sh
rfrps client studio --comp
rfrps proxy --client studio --comp -j
rfrps conn --comp -j
```

前两条命令按映射显示当前策略，JSON 的 `data.items[].compression` 为 `auto`、`on` 或 `off`。`compression_enabled` 为真表示允许压缩，实际仍可发送原始帧。已有连接在客户端重载后仍沿用建立时的策略，可用 `rfrps conn --comp` 查看。私有连接还可查看 `private_path`、`access_compression` 和 `provider_compression`，直连使用访问端策略，中转时两个客户端各自决定自己到网关一段的策略。

受限网络下可选用 [WebSocket 与 WSS](configuration_zh.md#websocket-与-wss) 和[自定义 DNS 与环境代理](configuration_zh.md#自定义-dns-与环境代理)。用 `rfrps ts -T wss` 或 `rfrps ts -T websocket` 查询实际会话。客户端 `rfrpc info -j` 显示 `custom_dns`、代理来源 `proxy_source`、代理跳数 `proxy_hops`、配置的源地址 `source_ip` 和拨号超时 `dial_timeout_ms`。源地址为 null 时由系统选择。修改路径后需重启。要恢复 TCP 直连，关闭 `transport.proxy_from_env`，删除代理表和 WebSocket 路径，将两端改为 `protocol = "tcp"` 并重启。

## 诊断网关运行状态

以下命令使用当前源码构建的原生网关。将 `office` 换成具名账户。省略 `-u` 可查询全部账户。

```sh
rfrps hb
rfrps pool -w
rfrps quota
rfrps hb -u office -j
rfrps help get heartbeats
```

| 命令 | 结果解读 |
|---|---|
| `rfrps hb` | 查看各会话的 Ping 和 Pong 次数、最近一次 Pong 及控制消息距今多久、当前读取剩余时间。任何完整控制消息都能结束本次读取，剩余时间不代表网络延迟。 |
| `rfrps pool -w` | 查看按需申请的工作连接，包括等待中、已分配、后端失败、超时和取消。命中预热连接不会计入等待。运行 `rfrps pool -d` 查看目标数和空闲数。 |
| `rfrps quota` | 查看全网关原生会话数及其上限，以及每个客户端已注册、生效、暂停的映射数和活动连接数。暂停映射仍计入注册数量。SSH 会话不占用原生会话名额。 |

会话计数在重连后重新开始。需要持续采集时，可开启[独立 Prometheus 入口](configuration_zh.md#prometheus-指标)。

## 排空与停止客户端

网关和客户端都需使用支持排空的原生版本。用运行客户端的同一操作系统用户执行命令，指定启动时的配置路径。默认启用的 `local_status` 提供本机管理入口，无需打开 `local_reload`。

**计划维护**时，直接运行 `rfrpc stop --grace 30s` 可停止新接入，最多等待 30 秒后退出。省略 `--grace` 会立即停止。若要先观察连接是否结束，再决定何时退出，可分步执行。

```sh
rfrpc drain -c rfrpc.toml
rfrpc info -c rfrpc.toml -j
rfrpc stop -c rfrpc.toml --grace 30s
```

- `drain` 会撤下本客户端的映射并关闭本地访问入口。共享监听端口继续服务其他成员。已建立的流可继续传输，包括 PTCP 中转与直连。UDP、PUDP、VNET 和空闲预热连接不延长等待时间。
- `info -j` 中的 `phase` 为 `draining`、`drained` 或 `drain_failed`，`drain_streams` 表示客户端尚在处理的流数。排空期间不再重连，拒绝新的重载和 Store 写入。排空后进程保留本机查询和停止功能。恢复服务需要先停止再启动。
- `stop -j` 返回 `outcome`。立即停止为 `stopped`，正常排空为 `drained`，超时强制关闭为 `timed_out`，网关提前断开为 `disconnected`。显式指定的 `--api-timeout` 只限制命令等待时间，已接受的停止操作仍会执行。
- 目录模式下，`-c` 只停止对应实例。进程收到 SIGTERM 或 Ctrl+C 后，所有原生实例共用 5 秒排空时间。再次发送信号将直接退出。即使关闭 `local_status`，系统信号仍可使用。使用容器或服务管理器时，请留足停止时间并核对自动重启策略。

## 运行中增加服务

使用快捷方式生成的客户端配置时，将下表追加到 `rfrpc.toml`。先确认网关允许 6001 端口，且第二个应用在 8081 监听。

```toml
[[services]]
name = "docs"
type = "tcp"
listen = ":6001"
target = "127.0.0.1:8081"
```

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload
rfrpc status
```

手写配置需要在启动时开启 `local_status`、`local_reload` 和 `dynamic_services`。更改认证信息或网关地址需要重启。重载失败时，先恢复上一份可用配置并检查运行中的映射，再重试。

## Linux 后台运行

DEB 和 RPM 将程序安装在 `/usr/bin`。在使用 systemd 的 Linux 主机上，可使用 [systemd 模板](examples/rfrp@.service)长期运行。使用压缩包安装时，先将 `ExecStart` 改为实际路径。先按[首次启动](#首次启动)交互式生成配置，停止前台进程，再切换到 systemd。

在已有可用 TOML 的目录下执行。以下示例假设新建系统账号，使用**自动生成的内嵌密钥**。若引用 `connection.key`、PEM 文件或插件数据，需按配置路径部署并授权相应文件。内网主机把 `role` 改为 `rfrpc`。

```sh
role=rfrps
sudo useradd --system --user-group --home-dir "/var/lib/$role" --shell /usr/sbin/nologin "$role"
sudo install -d -o "$role" -g "$role" -m 0700 "/var/lib/$role"
sudo install -o "$role" -g "$role" -m 0600 "$role.toml" "/var/lib/$role/$role.toml"
curl -fsSLo rfrp@.service https://raw.githubusercontent.com/HuChengSheng/rfrp/main/docs/examples/rfrp@.service
# Review the unit and adjust the binary path before installing.
sudo install -m 0644 rfrp@.service /etc/systemd/system/rfrp@.service
sudo -u "$role" "/usr/bin/$role" verify -c "/var/lib/$role/$role.toml"
sudo systemctl daemon-reload
sudo systemctl enable --now "rfrp@$role.service"
sudo journalctl -u "rfrp@$role.service" -n 50 --no-pager
```

分别在对应主机上查询。客户端必须指定与运行实例一致的配置路径。

```sh
sudo -u rfrps /usr/bin/rfrps status
sudo -u rfrpc /usr/bin/rfrpc status -c /var/lib/rfrpc/rfrpc.toml
```

### 升级与回退

**从 v0.1.1 升级**　v0.1.1 仍可继续使用 frp 兼容模式（`--mode frp`）。新版原生模式有较大升级，与 v0.1.1 不兼容。请先停止所有 v0.1.1 原生客户端，再在同一维护窗口升级网关和全部客户端。回退时同时恢复两端程序及配套配置。

**原生压缩配置变更**　请移除网关的 `transport.compression`。如果客户端配置包含 `dynamic_compression` 和 `services.compressible`，请将它们移除。客户端默认策略已改为 `auto`，需要保持不压缩的服务请显式设置 `compression = "off"`。使用旧开发版 Store 时先备份，在受保护的离线副本中移除服务条目的 `compressible` 字段。让客户端配置引用副本并通过校验后再切换。详见[压缩策略与继承规则](configuration_zh.md#压缩)。

保留两端配置、凭据、证书、插件数据和旧程序。Linux 上当前源码构建的 `rfrp-backup` 支持自动 TLS 与原生账户，包含配置目录内相对路径引用的密钥文件、OIDC 凭据和账户证书。归档最多包含 2048 个文件（含主配置），编码后总载荷上限为 16 MiB。签发私钥请离线保管。外部命令、环境变量、绝对路径、SSH 密钥和 Store 数据需单独准备。v0.1.1 的原生备份读取器要求完整双向 TLS 文件或显式明文 SCRAM。备份与原文件应同等保密。

先升级网关，后升级客户端。校验配置，用 `sudo systemctl restart rfrp@rfrps.service` 或 `sudo systemctl restart rfrp@rfrpc.service` 重启对应服务，并发起一次真实请求。回退时先停止受影响的实例，恢复配套的程序和配置，校验后再启动。Docker 部署见[容器维护](docker_zh.md#维护与排查)。

## 常见问题

**配置检查**　在服务实际使用的目录和环境中执行 `rfrps verify -c rfrps.toml` 或 `rfrpc verify -c rfrpc.toml`。原生模式会尽量指出 TOML、YAML、JSON 文件中的字段和行列。`services[1]` 指第二条映射，重载提示中的 `includes[0]` 指第一份分片。缺失字段可能指向所属配置段。按提示修改后重新校验。离线检查无法确认网络可达或端口空闲。

**重载失败**　按 `Field`、`Reason`、`Action` 检查涉及的字段、原因和建议操作。参见[可在线修改和需重启的设置](configuration_zh.md#重载)。如果请求超时，先查运行状态，再决定是否重试。

**连接失败**　在启用本机状态查询的原生客户端上执行 `rfrpc info -c rfrpc.toml -j`。查看 `last_failure.code` 和 `last_failure.hint`。代理错误还可能包含从 0 开始的 `proxy_hop` 和响应码 `status`。例如，`proxy_hop = 0` 且 `status = 407` 时先检查第一跳代理的凭据。相同失败在持续重试时 30 秒内只记录一次警告，重连成功后清空 `last_failure`。

会话过期后会自动显示登录表单。403 表示当前账号无权访问。遇到 404 可检查资源是否已移除，或返回仪表盘。已加载的控制台显示 503 时，请检查网关与网络后重试。服务完全离线时，新打开的浏览器标签页可能直接显示网络错误。

| 现象 | 优先检查 |
|---|---|
| 客户端无法连接 | 核对网关地址和两端协议。默认放通 TCP 7443，使用 [QUIC](configuration_zh.md#quic) 时放通 UDP 7443。对接官方 frp 时需要 `--mode frp`。 |
| 身份认证失败 | 核对 `auth.name` 和对应的凭据。省略名称时请求全局授权，填写名称时只验证该账户。自备证书时还要检查时钟、服务端名称及信任根。 |
| 端口注册失败 | 用 `rfrps usr office` 查看该账户的有效端口，核对全局上限 `auth.allow_ports`、控制端口、仪表盘端口及已有监听。 |
| 映射存在但业务请求失败 | 在客户端所在网络环境中直接访问后端，确认业务认证和请求协议。 |
| 两台客户端互相冲突 | 使用不同的 `client_id`，分别申请不同的网关端口。 |
| 目录里存在多个候选配置 | 用 `-c` 显式指定文件，重启前执行 `verify`。 |
| 忘记控制台密码 | 在网关目录执行 `rfrps admin reset` 后重启，详见[凭据说明](configuration_zh.md#管理页面与凭据)。 |

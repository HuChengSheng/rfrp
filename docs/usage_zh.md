# 安装与使用 rfrp

[中文首页](../README_zh.md) · [English](usage.md) · [配置参考](configuration_zh.md) · [Docker](docker_zh.md) · [frp 兼容模式](frp_zh.md) · [示例与演示](examples/README_zh.md)

[首次启动](#首次启动) · [映射](#映射-tcp-端口) · [运行状态](#查看运行状态) · [API](#网关只读-api) · [维护](#排空与停止客户端) · [备份](#linux-离线备份) · [排障](#常见问题)

## 安装

在**网关**安装 `rfrps`，在**内网主机**安装 `rfrpc`。默认在网关放通 TCP 7443 供客户端连接，再按需开放对外服务端口。例如，把内网网站映射到 TCP 6000 时，访问者使用浏览器打开 `http://网关地址:6000/`。

| 部署环境 | 选择方式 |
|---|---|
| Linux、Windows、macOS、BSD 或 Android | [v0.3.1 压缩包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1) · [所有版本](https://github.com/HuChengSheng/rfrp/releases) |
| Debian 12 或 Rocky Linux 9，x86_64 | [签名 APT、DNF 软件源](#签名软件源)或[独立安装包](#deb-与-rpm) |
| 容器 | [Docker Hub、GHCR 与 Compose](docker_zh.md) |
| 自行编译 | [从源码构建](#从源码构建) |

安装示例使用 **v0.3.1**。使用原生模式时，请[同步升级两端](#升级与回退)。如需连接官方程序，请使用 [frp 兼容模式](frp_zh.md)。

### 核对安装版本

在各自主机运行对应的命令。两端输出的第一个版本号都应为 **0.3.1**。第二个版本号 **0.72.0** 表示官方 frp 的兼容基准。

```text
$ rfrps --version
rfrps 0.3.1 (frp compatibility 0.72.0)
$ rfrpc --version
rfrpc 0.3.1 (frp v0.72.0)
```

下载压缩包后，按下方步骤与 [v0.3.1 的 SHA-256 清单](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrp_sha256_checksums.txt)核对。

### 选择压缩包

Unix 系统可运行 `uname -s` 和 `uname -m`。`x86_64` 选择 `amd64`，`aarch64` 和 Apple 芯片选择 `arm64`。Windows 压缩包为 ZIP，其他平台为 tar.gz。解压后可直接运行两端程序，随包 README 提供对应版本的在线指南。要试用 [TCP 与 UDP 演示](examples/README_zh.md#运行本机演示)，请从同版本 Git 标签获取示例。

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
  version=0.3.1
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
$base = "https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1"
$dir = "rfrp_0.3.1_windows_amd64"
Invoke-WebRequest "$base/$dir.zip" -OutFile "$dir.zip"
Invoke-WebRequest "$base/rfrp_sha256_checksums.txt" -OutFile "checksums.txt"
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath "$dir.zip").Hash.ToLowerInvariant()
if (-not ([IO.File]::ReadAllLines("$PWD/checksums.txt") -contains "$hash  $dir.zip")) { throw "SHA-256 mismatch" }
Expand-Archive -LiteralPath "$dir.zip" -DestinationPath .
Set-Location -LiteralPath $dir
.\rfrpc.exe --version
```

### DEB 与 RPM

按主机角色选择一个包。下面的文件适用于 **x86_64**。安装前核对 [SHA-256 清单](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrp_sha256_checksums.txt)。希望通过软件源验签和升级时，可直接[配置软件源](#签名软件源)。

| 系统 | 客户端 | 网关 |
|---|---|---|
| Debian 12 | [rfrpc.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc_0.3.1-1_amd64.deb) | [rfrps.deb](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps_0.3.1-1_amd64.deb) |
| Rocky Linux 9 | [rfrpc.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc-0.3.1-1.el9.x86_64.rpm) | [rfrps.rpm](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps-0.3.1-1.el9.x86_64.rpm) |

```sh
# Debian 12. Choose the role for this host.
sudo apt install ./rfrpc_0.3.1-1_amd64.deb
sudo apt install ./rfrps_0.3.1-1_amd64.deb

# Rocky Linux 9. Choose the role for this host.
sudo dnf install ./rfrpc-0.3.1-1.el9.x86_64.rpm
sudo dnf install ./rfrps-0.3.1-1.el9.x86_64.rpm
```

`rfrpc` 和 `rfrps` 可分别安装，也可安装在同一台主机上。安装不会自动启动服务或创建凭据。下一步请看[首次启动](#首次启动)。

### 从源码构建

使用 `v0.3.1` 标签和仓库中的 `Cargo.lock` 构建[配套示例](examples/README_zh.md)。建议记录 `git rev-parse HEAD` 的输出，确保两端使用同一份源码。

准备 Git、Rust 与 Cargo（已验证 1.97.1）、C/C++ 工具链、CMake 和 Perl。Debian 12 可安装 `build-essential cmake perl pkg-config` 等构建工具。常规编译使用仓库内的仪表盘资源。

```sh
git clone --branch v0.3.1 --depth 1 https://github.com/HuChengSheng/rfrp.git
cd rfrp
git rev-parse HEAD
cargo build --locked --release --bin rfrps --bin rfrpc
./target/release/rfrps --version
./target/release/rfrpc --version
```

在 Linux 和 macOS 上可从仓库根目录运行 [TCP 和 UDP 演示](examples/README_zh.md#运行本机演示)，脚本会启动两端和本机后端并核对回包。第二条命令让当前终端在后续步骤中优先使用这次构建的程序。

```sh
python3 docs/examples/dual/demo.py --bin-dir target/release
export PATH="$PWD/target/release:$PATH"
```

Windows 程序位于 `target\release`，带 `.exe` 后缀。也可以使用 GNU Make 执行 `make release` 构建工作区程序。修改 Vue 控制台后，使用 Docker 执行 `make web`，再重新编译网关。宿主机没有 Rust 时，可在仓库根目录使用 Docker 导出 Linux 程序。

```sh
docker build --target binaries --output type=local,dest=./out .
./out/rfrps --version
```

导出的 Linux 程序需要在匹配的 Linux 系统上运行。[Docker 部署指南](docker_zh.md)还提供了两端镜像的构建与运行方式。

### Docker

```sh
docker pull huchengsheng/rfrps:0.3.1
docker pull huchengsheng/rfrpc:0.3.1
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

使用自动 TLS 和具名授权时，请先在网关[为账户配置独立 Token](configuration_zh.md#隧道账户)，并用 `rfrps usr office` 核对端口。在客户端新目录运行 `rfrpc -s 192.168.1.3 --user office -m 6000:8080`，只输入 office 的密钥。使用全局授权时运行下面的命令。

```sh
# Private host. Replace the gateway address and enter only the Connection Key.
mkdir -m 700 client && cd client
rfrpc -s 192.168.1.3 -m 6000:8080
```

首次注册成功后生成 `rfrpc.toml`。下次在原目录直接运行 `rfrpc`。目标为 HTTP 服务时，在允许访问的主机上请求 `http://192.168.1.3:6000/`，将 IP 换成实际网关地址。

### 工作线程

`--workers` 设置 `rfrpc` 或 `rfrps` 使用的工作线程数。一般无需设置。要手动指定数量，请在启动命令中添加参数，修改后重启对应程序。

```sh
rfrpc --workers 2 -c rfrpc.toml
rfrps --workers auto -c rfrps.toml
```

| 版本 | 默认值 | 可用值 |
|---|---|---|
| v0.2.0 发行包 | `1` | `1`–`64`，或 `auto` 按可用 CPU 数选择，最多 64。 |
| v0.3.x | `auto` | 默认按可用的逻辑 CPU 数设置。手动填写正整数，超过可用 CPU 数的两倍时会提示并使用上限。无法检测 CPU 数时会警告并使用 `1`。 |

原生 QUIC 建议两端都保留 `--workers auto`。网关有多个可用 CPU 时，`rfrps` 会额外使用一个 I/O 线程，加快单客户端的未压缩传输。启用压缩或多个客户端同时在线时，新传输使用共享工作线程。手动指定线程数可关闭自动选择。

`rfrpc` 的自动选择还要求使用单份配置、发布至少一条服务，且所有服务和访问端都关闭压缩。修改压缩设置后，重启客户端可重新应用自动选择。

要限制同时进行的压缩和解压任务数，请查看 [`--codec-capacity`](configuration_zh.md#编解码容量)。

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
| `-p, --protocol` | 默认 TCP。可指定 `-p udp`。单条 `-m` 的后缀优先。 |
| `--key-file` · `--key-stdin` | 无人值守时二选一。文件方式保存路径引用，标准输入方式读取一行密钥。 |
| `--save` · `--no-save` | 明确追加到已有 TOML，或仅临时运行。 |

首次成功连接后会保存配置，除非指定 `--no-save`。已有配置时，快捷参数仅替换本次运行的映射列表。例如先停止客户端，再用 `rfrpc -m 6001:8081 --save` 向已有列表追加一条映射。替换或移除现有条目时直接编辑文件。换网关地址时需要重新提供凭据。

临时覆盖映射时会跳过 `store_file` 并关闭本机重载。用 `rfrpc -c rfrpc.toml` 正常重启即可重新使用已保存的映射。要修改运行中的实例，可用 [Store 命令](configuration_zh.md#持久化动态映射)或[重载配置文件](#运行中增加服务)。

### 申请空闲的网关端口

只把远程端口填为 `0`。单个 TCP 服务也可以写成 `-r 0 -l 8080`。

```sh
# Ask for independent TCP and UDP ports and keep the local targets fixed.
rfrpc -s 192.168.1.3 -m 0:8080 -m 0:5353/udp
# In a second terminal in the same directory, read the PORT column.
rfrpc st
```

保存的配置保留 `":0"`，以便客户端下次启动时重新申请。重连后请确认实际端口。使用 Docker 时，将[自动分配范围](configuration_zh.md#自动分配端口)限定在宿主机已发布的端口内。

### 同时映射 TCP 和 UDP

v0.3.x 原生模式允许 TCP 和 UDP 映射使用相同的端口号。以下示例把网关 TCP 和 UDP 的 6000 端口分别映射到同一台后端的 5000 端口。网关需同时放通这两种协议。容器部署请参考 [Docker 端口示例](docker_zh.md#udp-映射)。

```sh
rfrpc -s 192.168.1.3 -m 6000:192.168.1.50:5000/tcp -m 6000:192.168.1.50:5000/udp
# Client, in a second terminal
rfrpc status -t udp -j
# Gateway
rfrps udp 6000 -j
```

## 查看运行状态

网关还支持 OpenSSH 客户端发起的 [SSH 反向转发](configuration_zh.md#ssh-反向转发)。在网关启用 SSH 监听后，用 `rfrps help ssh`、`rfrps ssh` 和 `rfrps ts -T ssh` 查看用法、公钥指纹和在线会话。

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

`rfrps conn` 只列出活动连接。短请求可能在查询前就已结束。用 `rfrps ev` 查看最近的注册、撤销和断开事件。

原生模式下，`rfrps status -j` 的 `data.native_traffic` 从网关启动时开始累计。v0.3.0 只计入已结束的工作流，v0.3.1 也计入活动连接已转发的字节。`sent_plain` 是发往 rfrpc 的业务字节，`received_plain` 是来自 rfrpc 的业务字节。若脚本以前会把活动连接的字节加到累计值上，升级后请去掉这一步，避免重复统计。

网关将 SSH 流量单列在 `data.ssh_traffic`，运维监控页显示两者的业务字节合计。网关无法统计点对点直连流量。若需查看速率，请配置 [Prometheus 采集](configuration_zh.md#prometheus-指标)。

控制台默认跟随浏览器语言，未支持的语言会显示英语。可在右上角切换语言。

| 想查看的内容 | 在控制台中操作 |
|---|---|
| 某个端口由谁提供 | 依次打开**客户端 → 端口映射 → 活动连接**。 |
| 已结束的连接 | 已关闭的连接详情保留 15 分钟，最多保留最近 1,024 条。 |
| 没有活动连接时的流量 | 打开端口流量页，按协议和端口查询。统计从网关启动时开始，同一端口重新使用后继续累计。直连流量和没有独立入口端口的服务不计入。 |
| 数据是否已更新 | 仪表盘和运维监控在前台每 5 秒刷新，其他页面请手动刷新。 |
| 是否有新版 | 点击版本号查看同一主版本的稳定版发布。绿色表示已是最新版，黄色表示有更新，灰色表示暂时无法确认。 |

“当前版本”是正在运行的 `rfrps` 版本。控制台在前台时每 15 分钟检查一次，失败后 5 分钟重试。点击版本号展开面板，再点击**最新版本**旁的刷新图标，即可立即查询 GitHub。检查不会自动安装更新。

v0.3.0 和 v0.3.1 的网关会将成功的查询结果缓存 6 小时。请在缓存过期后重新加载控制台页面查看新版。

在内网主机的客户端目录执行 `rfrpc info -j` 或 `rfrpc status`，自定义路径用 `-c FILE` 指定。通过 `rfrpc help map` 查看快捷参数。

先用 `rfrpc st` 确认映射名称。[示例配置](examples/rfrpc.toml)中为 `web`，快捷命令 `-m 6000:8080` 生成的名称是 `tcp-6000`。请将下例中的 `web` 替换为实际名称。可以把全局参数放在状态命令前后。

```sh
rfrpc -c rfrpc.toml st -n web -j
rfrpc status --name web --mode=native --config=rfrpc.toml -j
```

修改文件后若配置已经无法解析，可用 `rfrpc --mode native -c rfrpc.toml info -j` 按路径查询运行中的实例，前提是启动时已启用本机管理通道。用 `rfrpc verify -c rfrpc.toml` 定位新文件中的错误。

可运行 `rfrpc st -H` 查看[网关路由健康状态](configuration_zh.md#从客户端查看路由健康状态)，或用 `rfrpc st web -H -j` 查询单个服务的 JSON 结果。

### 排查连接中断

先执行 `rfrpc st`，再用 `rfrpc info -j` 查看该服务的 `services[].work`。如果只有一条连接中断，请先确认客户端仍在线。

| 计数 | 含义和下一步 |
|---|---|
| `completed` | 正常结束。检查 HTTP 请求是否成功时，请看应用的响应码或访问日志。 |
| `reset` | 访问端或后端重置了连接。检查两端应用是否主动断开。v0.3.x 的 `rfrpc st` 也会显示 `RESET` 列。 |
| `policy_closed` | 因授权或服务变更而关闭。核对最近的重载操作和端口权限。 |
| `failed` | 转发失败或超时。若 `backend_errors` 也增加，请先从内网主机检查 `target` 是否可达。 |

启用日志后，按 `flow_id` 查找网关与客户端的对应记录。`reset` 需要两端都使用 v0.3.0 或更高版本，PTCP 还需同步更新访问端和提供端。v0.2.0 不提供该计数。

### 查看连接方式和压缩设置

用 `rfrps ts` 查看每个客户端是否启用 TLS 和 [TCP 多路复用](configuration_zh.md#tcp-多路复用)。v0.3.x 中 `WORK=mixed` 表示同时使用复用和独立连接。运行 `rfrpc info -j` 查看每条服务的 `multiplex`，或用 `rfrps conn -j` 核对当前连接。

当前版本可按映射和活动连接查看[原生压缩策略](configuration_zh.md#压缩)。将 `studio` 换成客户端标识。

```sh
rfrps client studio --comp
rfrps proxy --client studio --comp -j
rfrps conn --comp -j
```

前两条命令显示各映射当前的 `compression` 值。`compression_enabled` 为真表示允许压缩。重载前建立的连接仍可能使用旧设置，请用 `rfrps conn --comp` 核对。私有连接可根据 `private_path` 查看直连或中转方式，再核对 `access_compression` 和 `provider_compression`。

受限网络下可选用 [WebSocket 与 WSS](configuration_zh.md#websocket-与-wss) 和[自定义 DNS 与环境代理](configuration_zh.md#自定义-dns-与环境代理)。用 `rfrps ts -T wss` 或 `rfrps ts -T websocket` 查询实际会话。客户端 `rfrpc info -j` 显示 `custom_dns`、代理来源 `proxy_source`、代理跳数 `proxy_hops`、配置的源地址 `source_ip` 和拨号超时 `dial_timeout_ms`。源地址为 null 时由系统选择。修改路径后需重启。要恢复 TCP 直连，关闭 `transport.proxy_from_env`，删除代理表和 WebSocket 路径，将两端改为 `protocol = "tcp"` 并重启。

### 网关只读 API

原生网关开启[管理页面](configuration_zh.md#管理页面与凭据)后，可在网关本机使用 HTTP Basic 认证查询。每条命令都会提示输入控制台密码，使用其他用户名时请替换 `admin`。远程访问请使用管理入口的 HTTPS 地址和受信任的证书。

```sh
base=http://127.0.0.1:7500/api/rfrp/v1
curl -fsS -u admin "$base/clients"
curl -fsS -u admin "$base/mappings?port=6000"
curl -fsS -u admin "$base/connections?port=6000"
curl -fsS -u admin "$base/events"
```

| `GET /api/rfrp/v1/clients` 顶层字段 | 含义 |
|---|---|
| `native_sessions_used` | 网关当前占用的原生会话数，包含其他分页中的会话。 |
| `native_session_limit` | 网关允许的原生会话总数。 |
| `service_limit` | 单个原生会话最多可注册的服务数。 |

从 `items` 读取记录。若 `next_after` 非空，将其值作为 `?after=数字` 请求下一页。三个配额字段仅适用于 v1 客户端列表，早期响应可能省略，不能把缺失值当成零。v2 实时接口使用独立游标。未启用管理页面时可在本机用 `rfrps quota -j` 查询配额。

## 诊断网关运行状态

以下命令适用于原生网关。将 `office` 换成具名账户。省略 `-u` 可查询全部账户。

```sh
rfrps hb
rfrps pool -w
rfrps quota
rfrps hb -u office -j
rfrps help get heartbeats
```

| 命令 | 结果解读 |
|---|---|
| `rfrps hb` | 查看心跳次数及上次收到回复的时间。若长时间没有回复，请检查客户端是否在线。剩余超时时间不能用来判断网络延迟。 |
| `rfrps pool -w` | 查看等待、成功、失败、超时和取消的请求数。若等待或超时持续增加，用 `rfrps pool -d` 检查[预热连接](configuration_zh.md#工作连接)是否够用。 |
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
- 外部凭据命令阻塞在启动阶段时，可向客户端进程发送 SIGTERM 或按 Ctrl+C。客户端会取消凭据命令并清理子进程。目录模式下，其他实例仍可独立完成注册。

## 运行中增加服务

如果客户端启用了可写的 `store_file`，可以通过 [Store](configuration_zh.md#持久化动态映射) 增加映射，无需编辑 TOML。[本机演示](examples/README_zh.md#运行本机演示)用这种方式增加并撤销 TCP 6001。要将服务保存在主配置中，请按下面的步骤操作。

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
rfrpc reload -c rfrpc.toml --dry-run -j
# Review the changed services and substitute the returned preview_id.
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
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
curl -fsSLo rfrp@.service https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/rfrp@.service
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

## Linux 离线备份

先停止要备份的实例，再复制整个配置目录，包括分片、密钥、证书和目录内的 Store 文件。保留配套的程序或镜像摘要以便回退。[Docker 部署](docker_zh.md#备份挂载数据)还要保留持久卷中的数据。

**以下命令生成的副本含凭据，未经加密。** 请将副本保存在加密存储的私有目录中，放在原配置目录和网站根目录之外。示例沿用[首次启动](#首次启动)中的 `gateway/rfrps.toml`，请在可信的上级目录执行。

```sh
# Run as the service user from the parent directory of gateway/.
(
  set -eu
  umask 077
  snapshot=$(mktemp -d ./rfrp-snapshot.XXXXXXXX)
  cp -a gateway "$snapshot/gateway"
  diff -qr --no-dereference gateway "$snapshot/gateway"
  printf 'Snapshot saved in %s\n' "$snapshot"
)
```

先恢复到新目录。把示例目录名替换为上一步输出的实际名称，在校验前准备好外部文件和环境变量。

```sh
# Replace the example name with the directory printed above.
(
  set -eu
  snapshot=./rfrp-snapshot.XXXXXXXX
  test -d "$snapshot/gateway"
  restore=$(mktemp -d ./rfrp-restore.XXXXXXXX)
  cp -a "$snapshot/gateway" "$restore/gateway"
  diff -qr --no-dereference "$snapshot/gateway" "$restore/gateway"
  rfrps verify -c "$restore/gateway/rfrps.toml"
  printf 'Verified copy in %s/gateway\n' "$restore"
)
```

- 备份客户端时将两段命令中的 `gateway` 换成 `client`，并用 `rfrpc verify -c "$restore/client/rfrpc.toml"` 校验。使用原始 frp 配置时加上 `--mode frp`，文件名改为实际名称。
- 保留相对路径结构。另行备份目录外的文件，包括 `--key-file` 保存的绝对路径所指向的密钥、SSH 密钥、外部 Store 和符号链接指向的文件。在新主机上重新配置环境变量和凭据命令。
- 以运行服务的用户检查文件属主及权限，核对授权范围和已撤销的凭据。把服务指向校验通过的副本，启动后发起一次真实请求。确认成功前请保留原目录。

**已有加密归档。** v0.2.0 的安装包和镜像已移除独立备份工具。请保留当初创建归档的工具和独立备份密钥，升级前先用原工具恢复到新目录并核对恢复结果。

## 升级与回退

**原生模式**　v0.3.1 与 v0.2.0、v0.1.1 的原生协议无法互通。先备份配置、凭据和 Store 数据，排空流量后，在同一维护窗口升级网关、客户端、访问端和嵌入式应用。

**回退到 v0.2.0**　优先恢复该版本的配置备份。若保留新配置，请先删除 `[[services]]` 里的 `multiplex`、值为 `"auto"` 的 `transport.pool_count` 和启动参数 `--codec-capacity`。需要复用时在客户端的 `[transport]` 中设置 `multiplex = true`。

**frp 兼容模式**（`--mode frp`）可按端逐一替换，沿用原有 frp 配置格式。使用 OIDC 时请移除 `auth.oidc.insecureSkipVerify = true`，按需[配置信任身份服务的 CA](frp-settings_zh.md#oidc)。支持的版本见[安全维护范围](../SECURITY_zh.md)。

**从 v0.1.1 迁移原生压缩配置**　请移除网关的 `transport.compression`。如果客户端配置包含 `dynamic_compression` 和 `services.compressible`，请将它们移除。客户端默认策略已改为 `auto`，需要保持不压缩的服务请显式设置 `compression = "off"`。若旧版 Store 包含该字段，先备份，在受保护的离线副本中移除服务条目的 `compressible` 字段。让客户端配置引用副本并通过校验后再切换。详见[压缩策略与继承规则](configuration_zh.md#压缩)。

1. [备份配置和凭据](#linux-离线备份)，包括 Store 文件。离线保管签发私钥。先排空流量，再停止需要更新的程序。
2. 用新程序执行 `rfrps verify -c rfrps.toml` 和 `rfrpc verify -c rfrpc.toml`。如使用 frp 配置，请指定 `--mode frp` 和实际文件名。
3. 先启动网关，再启动客户端。使用 systemd 时依次运行 `sudo systemctl restart rfrp@rfrps.service` 和 `sudo systemctl restart rfrp@rfrpc.service`。Docker 部署见[容器维护](docker_zh.md#维护与排查)。
4. 用 `rfrpc st` 确认映射并发起一次真实请求。若需回退，停止两端，恢复配套的程序和配置，再按相同顺序启动。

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
| HTTP 可用但 UDP 超时 | 确认另行放通 UDP 端口。运行 `rfrps udp 6000 -j` 核对包长及丢弃计数。使用 frp 模式时另见 [IPv6 与报文限制](frp_zh.md#ipv6-与-udp)。 |
| 两台客户端互相冲突 | 使用不同的 `client_id`，分别申请不同的网关端口。 |
| 目录里存在多个候选配置 | 用 `-c` 显式指定文件，重启前执行 `verify`。 |
| 忘记控制台密码 | 在网关目录执行 `rfrps admin reset` 后重启，详见[凭据说明](configuration_zh.md#管理页面与凭据)。 |

# 安装与使用 rfrp

[中文首页](../README_zh.md) · [English](usage.md) · [配置参考](configuration_zh.md) · [Docker](docker_zh.md) · [frp 兼容模式](frp_zh.md) · [配置示例](examples/README_zh.md)

[安装](#安装) · [首次启动](#首次启动) · [快捷映射](#映射-tcp-端口) · [查看状态](#查看运行状态) · [热更新](#运行中增加服务) · [systemd](#linux-后台运行) · [备份与升级](#升级与回退) · [常见问题](#常见问题)

## 安装

在**公网服务器（网关）**安装 `rfrps`，在**内网机器**安装 `rfrpc`。网关默认使用 TCP `7443` 接收客户端连接，再按需放通对外业务端口（如 `6000`）。

| 部署环境 | 推荐方式 |
|---|---|
| Linux / Windows / macOS / BSD / Android | 下载 [v0.3.1 预编译压缩包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1)（解压即用） |
| Debian 12 / Rocky Linux 9 (`x86_64`) | 使用 [DEB / RPM 包](#deb-与-rpm)或 [APT / DNF 签名软件源](#签名软件源) |
| 容器环境 | 使用 [Docker / Compose 镜像](docker_zh.md) |
| 自行编译 | [从源码构建](#从源码构建) |

### 核对安装版本

```sh
rfrps --version   # 输出: rfrps 0.3.1 (frp compatibility 0.72.0)
rfrpc --version   # 输出: rfrpc 0.3.1 (frp v0.72.0)
```

> 原生模式请确保两端同为 **0.3.1**。如需对接官方 `frps` / `frpc`，请参考 [frp 兼容模式](frp_zh.md)。

### 选择压缩包

每个压缩包同时包含 `rfrps` 与 `rfrpc`。`x86_64` 选 `amd64`，`aarch64` / Apple Silicon 选 `arm64`。

| 系统 | 支持的架构后缀 |
|---|---|
| Linux (`tar.gz`) | `amd64`, `arm64`, `arm` (ARMv5TE), `arm_hf` (ARMv7), `riscv64`, `loong64`, `mips_hf`, `mipsle_hf`, `mips64`, `mips64le` |
| Windows (`zip`) | `amd64`, `arm64` |
| macOS (`darwin`, `tar.gz`) | `arm64`, `amd64` |
| FreeBSD / OpenBSD (`tar.gz`) | `amd64`, `arm64` |
| Android 9+ (`tar.gz`) | `arm64`（命令行二进制） |

**Linux / macOS**

在空目录运行。脚本按系统和架构选择下列包。Linux 的其他架构请从上表选择对应后缀。内网机器用 `role=rfrpc`，网关改为 `role=rfrps`。

| 系统 | Intel / AMD x86_64 | ARM64 |
|---|---|---|
| Linux | `linux_amd64` | `linux_arm64` |
| macOS | `darwin_amd64` | `darwin_arm64` (Apple Silicon) |

```sh
(
  set -eu
  role=rfrpc
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) platform=linux_amd64 ;;
    Linux-aarch64|Linux-arm64) platform=linux_arm64 ;;
    Darwin-x86_64) platform=darwin_amd64 ;;
    Darwin-arm64) platform=darwin_arm64 ;;
    *) echo "Choose the archive for your platform manually" >&2; exit 1 ;;
  esac
  dir="rfrp_0.3.1_$platform"
  file="$dir.tar.gz"
  base=https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1
  curl -fsSLo "$file" "$base/$file"
  curl -fsSLo sums.txt "$base/rfrp_sha256_checksums.txt"
  awk -v f="$file" '$2 == f {print; n++} END {if (n != 1) exit 1}' sums.txt > selected.sha256
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c selected.sha256
  else
    shasum -a 256 -c selected.sha256
  fi
  tar -xzf "$file"
  sudo mkdir -p /usr/local/bin
  sudo install -m 0755 "$dir/$role" "/usr/local/bin/$role"
)
```

**Windows PowerShell**

在新目录运行。ARM64 系统将 `$arch` 改为 `arm64`，网关将 `$role` 改为 `rfrps`。脚本先核对 SHA-256，再解压和运行。

```powershell
$arch = "amd64"
$role = "rfrpc"
$base = "https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1"
$dir = "rfrp_0.3.1_windows_$arch"
$file = "$dir.zip"
Invoke-WebRequest "$base/$file" -OutFile $file -ErrorAction Stop
Invoke-WebRequest "$base/rfrp_sha256_checksums.txt" -OutFile "sums.txt" -ErrorAction Stop
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file -ErrorAction Stop).Hash
$lines = [System.IO.File]::ReadAllLines((Resolve-Path -LiteralPath "sums.txt").Path)
if ($lines -notcontains "$hash  $file") { throw "SHA-256 verification failed for $file" }
Expand-Archive -LiteralPath $file -DestinationPath . -ErrorAction Stop
& ".\$dir\$role.exe" --version
```

### DEB 与 RPM

仅安装当前机器所需角色即可（`x86_64`）：

| 系统 | 客户端包 | 服务端包 |
|---|---|---|
| Debian 12 | [`rfrpc_0.3.1-1_amd64.deb`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc_0.3.1-1_amd64.deb) | [`rfrps_0.3.1-1_amd64.deb`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps_0.3.1-1_amd64.deb) |
| Rocky Linux 9 | [`rfrpc-0.3.1-1.el9.x86_64.rpm`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrpc-0.3.1-1.el9.x86_64.rpm) | [`rfrps-0.3.1-1.el9.x86_64.rpm`](https://github.com/HuChengSheng/rfrp/releases/download/v0.3.1/rfrps-0.3.1-1.el9.x86_64.rpm) |

```sh
# Debian 12（网关换成 rfrps）
sudo apt install ./rfrpc_0.3.1-1_amd64.deb

# Rocky Linux 9（网关换成 rfrps）
sudo dnf install ./rfrpc-0.3.1-1.el9.x86_64.rpm
```

### 从源码构建

需准备 Git、Rust（1.97.1+）、C/C++ 编译器、CMake 与 Perl：

```sh
git clone --branch v0.3.1 --depth 1 https://github.com/HuChengSheng/rfrp.git
cd rfrp
cargo build --locked --release --workspace --bins
./target/release/rfrps --version
```

修改 `web/` 前端后，先执行 `make web` 更新内嵌静态资源再编译。若本机未安装 Rust，也可用 Docker 直接导出 Linux 二进制：`docker build --target binaries --output type=local,dest=./out .`。

### Docker

```sh
docker pull huchengsheng/rfrps:0.3.1
docker pull huchengsheng/rfrpc:0.3.1
```

详见 [Docker 与 Compose 部署指南](docker_zh.md)。

## 签名软件源

[官方签名软件源](https://huchengsheng.github.io/rfrp/)跟随最新稳定版更新。导入前请核对 GPG 公钥指纹 `D6CD 8E87 06D0 6A86 A64C 725B D13C C525 645B 23AD`：

```sh
curl -fsSLo rfrp.asc https://huchengsheng.github.io/rfrp/rfrp.asc
gpg --show-keys --fingerprint rfrp.asc
```

### Debian 12 amd64

```sh
sudo install -D -m 0644 rfrp.asc /etc/apt/keyrings/rfrp.asc
echo 'deb [arch=amd64 signed-by=/etc/apt/keyrings/rfrp.asc] https://huchengsheng.github.io/rfrp/apt bookworm main' | sudo tee /etc/apt/sources.list.d/rfrp.list
sudo apt update && sudo apt install rfrpc   # 网关改为 rfrps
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
sudo dnf install rfrpc   # 网关改为 rfrps
```

## 首次启动

在网关和客户端各建一个独立私有目录运行：

```sh
# 1. 网关主机：首次运行自动生成 rfrps.toml 并输出 Connection Key 与仪表盘密码
mkdir -m 700 gateway && cd gateway || exit 1
rfrps
```

```sh
# 2. 内网主机：替换网关 IP，按提示输入 Connection Key，成功后自动保存 rfrpc.toml
mkdir -m 700 client && cd client || exit 1
rfrpc -s 203.0.113.10 -m 6000:8080
```

- 后台或容器无交互终端时，凭据会写入 `.rfrps-bootstrap`，保存后删除该临时文件即可。不需要仪表盘可在首次启动时加 `--no-web`。
- 自动配置默认监听所有 IPv4 网卡并放开较大端口范围；正式环境建议在 `rfrps.toml` 的 `[auth]` 中收窄 `allow_ports = ["6000"]`，用 `rfrps verify -c rfrps.toml` 校验后重启。

### 工作线程

`--workers` 默认值为 `auto`（按逻辑 CPU 核心数自动调节，一般无需手动指定）。如需固定线程数，可在启动命令中加入 `--workers 2`；限制并发压缩任务数可配合 [`--codec-capacity`](configuration_zh.md#编解码容量)。

原生 QUIC 建议保留 `--workers auto`。有多个可用 CPU 时，独立网关为单客户端的未压缩传输额外使用一个 I/O 线程。启用压缩或多个客户端在线时，新传输使用共享工作线程。独立客户端只加载一份原生 QUIC 配置、发布至少一项服务且所有服务和访问端均关闭压缩时，自动选用单线程。改动压缩设置后重启客户端可重新选择。手动指定线程数会关闭自动选择。

## 映射 TCP 端口

以下命令是三种独立用法，每次选择一条。首次注册成功后自动保存 `rfrpc.toml`，仅本次使用可加 `--no-save`。已有同一网关的 TOML 时，快捷映射默认只在本次运行中替换映射，`--save` 才会追加并保存。已有配置会复用其中的账户和密钥。要更换凭据请编辑配置，切换账户或网关可使用独立目录。

`--key-file` 和 `--key-stdin` 示例适用于新目录。使用已有同一网关的配置时请省略这两个参数。先核对网关端口授权。若 `allow_ports` 已收窄到 `["6000"]`，使用下面的 `8080` 或 `6001` 前需另行授权。

```sh
# 网关 8080 -> 本机 127.0.0.1:8080（同端口号）
rfrpc -s 203.0.113.10 -l 8080
```

```sh
# 网关 6000 -> 本机 8080，网关 6001 -> 局域网另一台主机 192.168.1.100:8081
rfrpc -s 203.0.113.10 -m 6000:8080 -m 6001:192.168.1.100:8081
```

```sh
# 无人值守启动（从密钥文件读取 Connection Key）
rfrpc -s 203.0.113.10 --key-file connection.key -m 6000:8080
```

| 常用参数 | 说明 |
|---|---|
| `-s, --server` / `-P, --server-port` | 网关地址（可带端口）；默认控制端口 `7443`。 |
| `-m, --map` | `远程端口:本地端口` 或 `远程端口:目标IP:本地端口`，支持 `/tcp`、`/udp` 后缀，可重复指定。 |
| `-l` / `-r` / `-i` / `-n` | 单条映射的本地端口、远程端口、本地 IP（默认 `127.0.0.1`）与服务名。 |
| `--user` | 使用网关上的[具名账户](configuration_zh.md#隧道账户)登录。 |
| `--key-file` / `--key-stdin` | 从文件或标准输入读取密钥，适合脚本启动。 |
| `--save` / `--no-save` | 追加保存到已有 `rfrpc.toml`，或仅临时运行不写盘。 |

### 申请空闲的网关端口

将远程端口设为 `0`，网关会在授权范围内分配空闲端口。保持客户端运行，在同一目录另开终端执行 `rfrpc st`。

```sh
rfrpc -s 203.0.113.10 -m 0:8080 -m 0:5353/udp
```

```sh
# 在同一目录另开终端
rfrpc st
```

### 同时映射 TCP 和 UDP

TCP 与 UDP 可以使用网关上的同一个端口号（记得在防火墙或 Docker 中同时放通 TCP 和 UDP）：

```sh
rfrpc -s 203.0.113.10 -m 6000:192.168.1.50:5000/tcp -m 6000:192.168.1.50:5000/udp
```

## 查看运行状态

- **Web 仪表盘**：在网关本机访问 [http://127.0.0.1:7500/](http://127.0.0.1:7500/)，使用初始化生成的控制台密码登录（非 Connection Key，配置详见[管理页面与凭据](configuration_zh.md#管理页面与凭据)）。右上角可切换语言，支持查看在线客户端、映射、活动连接及网关启动以来的累计端口流量。

**版本检查。** 侧栏显示正在运行的网关版本。绿色表示与同一主版本系列的最新稳定版一致，黄色表示有更新，灰色表示暂时无法确认。**v0.3.0 和 v0.3.1** 会缓存成功结果 6 小时，待网关缓存过期后重新加载页面。**v0.3.1 之后的 main 分支**在页面可见时每 15 分钟复查，失败后 5 分钟重试。点击版本号展开面板，再点击“最新版本”旁的刷新图标可立即查询。检查不会自动安装更新。

![网关控制台登录页](assets/sign-in-zh.png)

- **命令行查询**（用启动进程的同一系统用户执行，`-j` 输出 JSON）：

```sh
# 服务端（网关）
rfrps status              # 总体概况与累计流量
rfrps clients             # 在线客户端列表
rfrps proxies -p 6000     # 端口映射状态
rfrps conn -p 6000        # 当前活动连接（短连接请求结束后可看 rfrps ev 事件记录）

# 客户端
rfrpc st                  # 本机所有映射状态（加 -H 可连带查询网关路由健康检查）
rfrpc info -j             # 详细会话、连接池与最近一次错误提示
```

### 排查连接中断

运行 `rfrpc info -j` 查看对应服务的 `services[].work` 统计：

- `completed`：正常完成传输。
- `reset`：访问者或后端应用主动重置了连接（`rfrpc st` 的 `RESET` 列同步显示）。
- `policy_closed`：因端口撤权或配置重载被网关关闭。
- `failed`：转发失败或后端不可达（重点检查客户端能否直接连通 `target`）。

### 查看连接方式和压缩设置

```sh
rfrps ts                  # 查看各客户端的传输协议、TLS 与多路复用状态
rfrps client --comp       # 查看各映射的压缩策略（auto / on / off）
```

### 网关只读 API

启用 `[web]` 后，可通过 HTTP Basic 认证拉取只读 JSON 数据（分页使用 `?after=<next_after>`）：

```sh
base=http://127.0.0.1:7500/api/rfrp/v1
curl -fsS -u admin "$base/clients"
curl -fsS -u admin "$base/mappings?port=6000"
curl -fsS -u admin "$base/connections?port=6000"
```

## 诊断网关运行状态

```sh
rfrps hb          # 客户端心跳时间
rfrps pool -w     # 工作连接池等待与超时计数（配合 rfrps pool -d 查看空闲数）
rfrps quota       # 全网关会话配额与各客户端映射/连接数
```

## 排空与停止客户端

计划停机维护时，可先撤下入口、等待存量连接传完再退出：

```sh
# 停止接收新连接，最多等待 30 秒让已有连接自然结束后退出
rfrpc stop -c rfrpc.toml --grace 30s
```

也可先执行 `rfrpc drain -c rfrpc.toml` 并通过 `rfrpc info -c rfrpc.toml -j` 观察 `drain_streams` 归零后再停止。

## 运行中增加服务

先确保网关允许新端口。例如，保留 6000 并开放 6001 时，将 `[auth]` 下的 `allow_ports` 改为 `["6000-6001"]`，同时核对具名账户的端口范围。启动网关或执行 `rfrps reload users` 后，选择以下一种方式。

1. **通过配置文件热重载**（要求 `rfrpc.toml` 已开启 `local_reload = true` 和 `dynamic_services = true`）：编辑 `rfrpc.toml` 添加新的 `[[services]]` 后预览并应用：

```sh
rfrpc verify -c rfrpc.toml
rfrpc reload -c rfrpc.toml --dry-run -j
rfrpc reload -c rfrpc.toml --if-preview PREVIEW_ID
```

2. **通过 Store 在线保存。** 保持 `local_status` 开启，设置 `local_reload = true`、`dynamic_services = true` 和 `store_file = "routes.store"`。首次启用或更改路径后重启客户端，确保存储目录可写。在客户端目录另开终端执行 `rfrpc store add docs 6001:8081`。详见[持久化动态映射](configuration_zh.md#持久化动态映射)。

## Linux 后台运行

从已验证的配置目录执行。先停止前台实例，避免端口冲突。以下为全新安装，已有系统账户时跳过 `useradd`。网关使用 `role=rfrps`，客户端改成 `role=rfrpc`。DEB/RPM 使用 `/usr/bin`，手动安装到 `/usr/local/bin` 时修改 `bindir`。同一主机上的两个角色共用服务模板，请使用同一程序目录。

示例复制主配置和引用的 `connection.key`。使用内联密钥时跳过密钥复制。若使用具名账户、TLS、分片或 Store，按原相对路径部署所需文件，保留目录结构。目录归服务账户所有并设为 `0700`，密钥和配置设为 `0600`。绝对路径也要允许服务账户访问。

```sh
role=rfrps
bindir=/usr/bin
dest="/var/lib/$role"
sudo useradd --system --user-group --home-dir "$dest" --shell /usr/sbin/nologin "$role"
sudo install -d -o "$role" -g "$role" -m 0700 "$dest"
sudo install -o "$role" -g "$role" -m 0600 "$role.toml" "$dest/$role.toml"
if [ -f connection.key ]; then
  sudo install -o "$role" -g "$role" -m 0600 connection.key "$dest/connection.key"
fi
```

补齐其他依赖后，在同一终端用服务账户校验。仅在校验成功后启动服务。

```sh
(
  set -eu
  sudo -u "$role" "$bindir/$role" verify -c "$dest/$role.toml"
  curl -fsSLo rfrp@.service https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/rfrp@.service
  sed "s|^ExecStart=/usr/bin/|ExecStart=$bindir/|" rfrp@.service > rfrp@.local.service
  sudo install -m 0644 rfrp@.local.service /etc/systemd/system/rfrp@.service
  sudo systemctl daemon-reload
  sudo systemctl enable --now "rfrp@$role.service"
)
```

确认服务启动后查看日志和运行状态。

```sh
sudo journalctl -u "rfrp@$role.service" -n 50
if [ "$role" = rfrpc ]; then
  sudo -u "$role" "$bindir/$role" status -c "$dest/$role.toml"
else
  sudo -u "$role" "$bindir/$role" status
fi
```

## Linux 离线备份

升级或迁移前，先停止对应实例，将整个配置目录（含主文件、`includes` 分片、密钥、证书与 `routes.store`）连同权限完整复制到安全的私有备份目录，并用 `verify` 确认副本可用：

```sh
umask 077
cp -a gateway gateway-backup-$(date +%Y%m%d)
rfrps verify -c gateway-backup-$(date +%Y%m%d)/rfrps.toml
```

Docker 部署请一并备份挂载目录与命名卷（见[备份挂载数据](docker_zh.md#备份挂载数据)）。

## 升级与回退

- **原生模式需双端同步升级**：**v0.3.1** 与 v0.2.0 / v0.1.1 原生协议不互通。请先备份配置目录和旧二进制程序，排空流量后同时替换 `rfrps` 与所有 `rfrpc`，先启动网关再启动客户端。
- **frp 兼容模式（`--mode frp`）可逐端升级**：保持原有 `frps.toml` / `frpc.toml`，可单独升级其中一端（使用 OIDC 时需移除 `auth.oidc.insecureSkipVerify = true`）。
- **快速回退**：停止新进程，恢复备份的旧版程序及对应配置目录，按“先网关、后客户端”重启并用 `rfrpc st` 确认映射恢复。

## 常见问题

| 现象 | 排查方法 |
|---|---|
| 配置文件报错 | 运行 `rfrps verify -c rfrps.toml` 或 `rfrpc verify -c rfrpc.toml` 查看具体字段与行列号。 |
| 客户端连不上网关 | 执行 `rfrpc info -j` 查看 `last_failure`。检查网关 `7443` 端口防火墙（QUIC 需放通 UDP `7443`）；连接官方 frps 请加 `--mode frp`。 |
| 身份认证失败 | 检查两端 Connection Key 是否一致；具名账户需核对客户端 `auth.name` 与网关 `[auth.users.<名称>]`。 |
| 端口注册被拒绝 | 检查网关 `auth.allow_ports`（及具名账户 `allow_ports`）是否包含该端口，确认端口未被其他进程占用。 |
| 映射已运行但访问不通 | 在 `rfrpc` 所在机器直接访问 `target`（如 `curl 127.0.0.1:8080`），确认本地服务正常且网关防火墙已放通该业务端口。 |
| TCP 正常但 UDP 不通 | 确认网关防火墙及 Docker `-p 6000:6000/udp` 已单独放通 UDP；运行 `rfrps udp 6000 -j` 检查是否有丢包。 |
| 忘记仪表盘密码 | 自动生成的 TOML 含 `web.password_hash` 时运行 `rfrps admin reset -c rfrps.toml`。手写的 `web.password` 请直接修改。两种方式均需重启网关。[非交互重置说明](configuration_zh.md#管理页面与凭据) |

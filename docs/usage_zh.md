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

网关会为客户端生成**连接密钥**，另为仪表盘生成独立的 **admin 密码**。非交互启动时请在私有终端中从 `.rfrps-bootstrap` 领取。安全保存凭据后移除这个临时文件，保留 `rfrps.toml`。首次运行 `rfrps --no-web` 可跳过管理页初始化。

分发密钥前请检查 `proxy_bind` 和 `auth.allow_ports`。自动配置默认在所有 IPv4 接口监听映射端口。可在已有 `[auth]` 表中将授权改为 `allow_ports = ["6000"]`，将注册限制在示例端口。修改后先校验再重启。业务应用需单独认证。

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
| `-m, --map` | 格式为 `远程端口:本地端口` 或 `远程端口:目标主机:本地端口`，可重复，允许添加 `/tcp` 后缀。 |
| `-l, --local-port` · `-r, --remote-port` · `-i, --local-ip` | 单服务映射可使用这组参数代替 `-m`。远程端口默认与本地相同，后端地址默认 `127.0.0.1`。 |
| `-n, --name` | 单条映射的名称，默认 `tcp-<远程端口>`。 |
| `-p, --protocol` | 原生快捷映射目前支持 TCP。需要 UDP 等代理类型时使用 [frp 兼容模式](frp_zh.md)。 |
| `--key-file` · `--key-stdin` | 无人值守时二选一。文件方式保存路径引用，标准输入方式读取一行密钥。 |
| `--save` · `--no-save` | 明确追加到已有 TOML，或仅临时运行。 |

首次成功连接后会保存配置，除非指定 `--no-save`。已有配置时，快捷参数仅替换本次运行的映射列表。例如先停止客户端，再用 `rfrpc -m 6001:8081 --save` 向已有列表追加一条映射。替换或移除现有条目时直接编辑文件。换网关地址时需要重新提供凭据。

## 查看运行状态

[网关控制台](http://127.0.0.1:7500/) 使用初始化时生成的管理员密码。Connection Key 仅用于客户端连接。详见[登录与会话配置](configuration_zh.md#管理页面与凭据)。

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

保存两端配置、引用的凭据、证书、插件数据及旧版程序或安装包。备份应与原文件同等保密。Linux 上的 `rfrp-backup` 支持特定的离线身份和 Store 布局，外置 Token 文件需要单独备份。v0.1.1 的原生备份读取器要求完整的双向 TLS 文件组或显式明文 SCRAM。默认自动证书的 Token 部署请另外妥善备份实际配置和密钥。

先升级网关，后升级客户端。校验配置，用 `sudo systemctl restart rfrp@rfrps.service` 或 `sudo systemctl restart rfrp@rfrpc.service` 重启对应服务，并发起一次真实请求。回退时先停止受影响的实例，恢复配套的程序和配置，校验后再启动。Docker 部署见[容器维护](docker_zh.md#维护与排查)。

## 常见问题

会话过期后会自动显示登录表单。403 表示当前账号无权访问。遇到 404 可检查资源是否已移除，或返回仪表盘。已加载的控制台显示 503 时，请检查网关与网络后重试。服务完全离线时，新打开的浏览器标签页可能直接显示网络错误。

| 现象 | 优先检查 |
|---|---|
| 客户端无法连接 | 核对 TCP 7443、网关地址和两端模式。对接官方 frp 时需要 `--mode frp`。 |
| 身份认证失败 | 使用对应网关的 Connection Key。管理员密码用于仪表盘。文件证书模式还要检查时钟及信任根。 |
| 端口注册失败 | 核对 `auth.allow_ports`、控制端口、仪表盘端口以及已有监听。 |
| 映射存在但业务请求失败 | 在客户端所在网络环境中直接访问后端，确认业务认证和请求协议。 |
| 两台客户端互相冲突 | 使用不同的 `client_id`，分别申请不同的网关端口。 |
| 目录里存在多个候选配置 | 用 `-c` 显式指定文件，重启前执行 `verify`。 |
| 忘记管理员密码 | 在网关目录执行 `rfrps admin reset` 后重启，详见[凭据说明](configuration_zh.md#管理页面与凭据)。 |

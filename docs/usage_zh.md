# rfrp 使用指南

[中文首页](../README_zh.md) · [English](usage.md) · [原生配置](configuration_zh.md) · [frp 兼容模式](frp_zh.md)

## 安装

在内网主机安装客户端 `rfrpc`，在公网主机安装网关 `rfrps`。从 [GitHub Releases](https://github.com/HuChengSheng/rfrp/releases) 选择与系统和 CPU 匹配的压缩包，解压前将 SHA-256 摘要与同一版本的 `rfrp_sha256_checksums.txt` 核对。Linux 用户也可以使用[签名软件源](#签名软件源)。

| 系统 | 架构后缀 |
|---|---|
| Linux | `amd64`、`arm64`、`arm`、`arm_hf`、`riscv64`、`loong64`、`mips_hf`、`mipsle_hf`、`mips64`、`mips64le` |
| Windows、macOS | `amd64`、`arm64` |
| FreeBSD、OpenBSD | `amd64`、`arm64` |
| Android 9 及以上 | `arm64`（命令行程序） |

以实际发布文件为准。Linux 需要 glibc 和 libgcc。32 位 ARM 的 `arm` 使用软浮点，`arm_hf` 使用硬浮点。32 位 MIPS 仅提供硬浮点包。Debian 12 和 Rocky Linux 9 的 x86_64 用户也可下载单独的 DEB 或 RPM，执行 `sudo apt install ./文件名.deb` 或 `sudo dnf install ./文件名.rpm`。两个安装包都包含 `rfrp-backup`。

### 从源码构建

在项目根目录运行 Cargo。需要较新的 Rust 工具链和原生依赖所需的 C/C++ 构建工具。Dockerfile 使用 Rust 1.97 构建镜像。网关已嵌入构建好的仪表盘，常规后端编译无需安装 Node.js。

```sh
cargo build --release --locked --bin rfrps --bin rfrpc
```

两个程序位于 `target/release/`。将 `rfrps` 放在网关，将 `rfrpc` 放在内网主机，分别加入命令搜索路径。Windows 可执行文件带 `.exe` 后缀。两端使用各自的私有工作目录保存运行配置。接着可按[快速开始](../README_zh.md#快速开始)操作，或使用[单机回环配置](configuration_zh.md#网关)练习。

### Docker

从 Docker Hub 拉取[网关](https://hub.docker.com/r/huchengsheng/rfrps)和[客户端](https://hub.docker.com/r/huchengsheng/rfrpc)。同一版本也可以从 GHCR 拉取，在镜像名前加 `ghcr.io/` 即可。两个镜像均提供 AMD64、ARM64、ARMv7 和 RISC-V 64 版本，并包含 `rfrp-backup`。

以下网关示例发布隧道端口 TCP 7443 和业务端口 TCP 6000。启动前请根据实际需要限制宿主机监听地址和访问来源。

```sh
docker pull huchengsheng/rfrps:0.1.0
docker pull huchengsheng/rfrpc:0.1.0
docker run -d --name rfrps -v rfrps-config:/etc/rfrp \
  -p 7443:7443 -p 6000:6000 huchengsheng/rfrps:0.1.0
```

镜像使用 UID 65532，在 `/etc/rfrp` 下运行。两端各自挂载持久化、可写的卷。网关首次启动会写入私有文件 `.rfrps-bootstrap`。请在可信终端执行 `docker exec rfrps cat /etc/rfrp/.rfrps-bootstrap` 领取，避免内容进入日志。妥善保存凭据后移除卷中的初始化副本，保留 `rfrps.toml` 以便重启。

使用 Docker 启动客户端时，把准备好的[客户端配置](configuration_zh.md#客户端)和独立的密钥文件放入名为 `rfrpc-config` 的另一个卷。将 `server` 设置为容器可访问的网关地址，`target` 指向共享 Docker 网络中的服务名或其他可达主机。容器里的 `127.0.0.1` 指向该容器自身。使用指定业务网络时加上 `--network` 及网络名称。

```sh
docker run -d --name rfrpc -v rfrpc-config:/etc/rfrp huchengsheng/rfrpc:0.1.0
```

运行 `docker exec rfrps rfrps status` 查看网关状态。仪表盘默认只监听容器回环地址，仅发布 7500 无法对外提供页面。远程访问前请配置[管理页面 HTTPS](configuration_zh.md#管理页面与凭据)。

如需本地构建，在仓库根目录运行以下命令，并将示例中的镜像名替换为 `rfrp-server` 或 `rfrp-client`。

```sh
docker build --target server -t rfrp-server .
docker build --target client -t rfrp-client .
```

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

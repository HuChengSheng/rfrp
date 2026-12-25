# 使用 Docker 部署 rfrp

[中文首页](../README_zh.md) · [English](docker.md) · [配置参考](configuration_zh.md) · [二进制安装](usage_zh.md#安装)

[单机演示](#单机演示) · [分机部署](#分机部署) · [Docker 命令行](#docker-命令行) · [动态映射](#保存动态映射) · [QUIC / UDP](#udp-映射) · [备份与排查](#维护与排查)

| 角色 | Docker Hub | GitHub Container Registry |
|---|---|---|
| 服务端（网关） | [`huchengsheng/rfrps:0.3.1`](https://hub.docker.com/r/huchengsheng/rfrps) | [`ghcr.io/huchengsheng/rfrps:0.3.1`](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrps) |
| 客户端 | [`huchengsheng/rfrpc:0.3.1`](https://hub.docker.com/r/huchengsheng/rfrpc) | [`ghcr.io/huchengsheng/rfrpc:0.3.1`](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrpc) |

- 支持架构：`linux/amd64`、`linux/arm64`、`linux/arm/v7`、`linux/riscv64`。
- 容器默认以 UID/GID **`65532:65532`** 在 `/etc/rfrp` 下运行，镜像入口已是 `rfrps` / `rfrpc`，参数可直接跟在镜像名后。
- 原生模式两端请保持同版本（`:0.3.1`）。

## 单机演示

在一台机器上体验完整转发链路（仅在本机 `127.0.0.1:6000` 暴露演示 HTTP 服务，自动生成临时连接密钥）：

```text
127.0.0.1:6000 → gateway:6000 ⇄ TLS 1.3 (gateway:7443) ⇄ client → origin:8080
```

已有源码时，进入 `docs/examples/docker`，从 `docker compose up -d` 开始。也可以在新目录下载三份模板并启动。

```sh
mkdir rfrp-demo && cd rfrp-demo
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"

docker compose up -d
curl --retry 10 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/
```

看到 `Hello through rfrp` 即表示隧道已打通！可继续用 `docker compose exec gateway rfrps proxies` 查看映射，体验完毕执行 `docker compose down` 停止（加 `-v` 会一并删除演示密钥卷）。

## 分机部署

正式部署时，在公网网关和内网机器分别建目录。因容器运行用户为 `65532:65532`，挂载目录与配置文件需赋予该 UID 权限，且不要把密钥直接写进环境变量或 `compose.yaml`。

### 1. 准备网关

在公网网关上下载 [compose.gateway.yaml](examples/docker/compose.gateway.yaml) 与 [rfrps.toml](examples/docker/rfrps.toml)，生成一份共享密钥 `connection.key`（安全传一份给客户端）：

```sh
umask 077
mkdir -m 700 rfrp-gateway && cd rfrp-gateway || exit 1
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.gateway.yaml"
curl -fsSLO "$base/rfrps.toml"
openssl rand -base64 32 > connection.key

sudo install -d -m 0700 -o 65532 -g 65532 gateway
sudo install -m 0600 -o 65532 -g 65532 rfrps.toml connection.key gateway/
docker compose up -d
docker compose exec gateway rfrps status
```

> 模板默认把业务端口绑定在宿主机回环 `- "127.0.0.1:6000:6000/tcp"`（适合前面接 Nginx/Caddy）；如需直接公网访问 `6000`，请在确认应用自身认证后修改 `compose.yaml` 的端口绑定。

### 2. 接入内网主机

在内网主机下载 [compose.client.yaml](examples/docker/compose.client.yaml) 与 [rfrpc.toml](examples/docker/rfrpc.toml)，放入网关传来的同一份 `connection.key`：

```sh
mkdir -m 700 rfrp-client && cd rfrp-client || exit 1
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.client.yaml"
curl -fsSLO "$base/rfrpc.toml"
```

编辑 `rfrpc.toml`，把 `server` 改为你的公网网关地址，并按后端实际位置修改 `[[services]]` 里的 `target`：

```toml
server = "203.0.113.10:7443"
client_id = "office-a"
```

| 内网服务在哪里 | `target` 写法示例 | 注意事项 |
|---|---|---|
| 同一 Docker 网络内的其他容器 | `"app:8080"` | 将客户端和 `app` 加入同一个网络，使用服务名和容器内端口。 |
| 局域网内的其他机器 | `"192.168.1.50:8080"` | 确认客户端容器能访问该局域网 IP。 |
| 客户端所在的 Docker 宿主机 | `"host.docker.internal:8080"` | Linux Docker 需在 `client` 服务下加 `extra_hosts: ["host.docker.internal:host-gateway"]`，且宿主机应用不能只监听 `127.0.0.1`。 |

如果删除 `origin` 演示服务，请同时移除 `client` 下的 `depends_on: [origin]`，并把 `target` 改成实际后端。如果把同一 Compose 项目中的服务重命名为 `app`，也可以将依赖同步改成 `depends_on: [app]`。安装配置后，先校验再启动。

```sh
sudo install -d -m 0700 -o 65532 -g 65532 client
sudo install -m 0600 -o 65532 -g 65532 rfrpc.toml connection.key client/
docker compose config --quiet && docker compose up -d
docker compose exec client rfrpc status -c /etc/rfrp/rfrpc.toml
```

## Docker 命令行
以下两种网关启动方式选一种。方式 B 在各自主机上执行对应角色的命令。单独运行的客户端无法直接解析 Compose 演示服务 `origin`，请把 `target` 换成容器可达的实际地址。方式 A 生成的密钥需安全传给客户端，保存凭据后删除 `.rfrps-bootstrap`。
不使用 Compose 时，可直接用 `docker run` 启动：

```sh
# 方式 A：空命名卷一键初始化网关，从 .rfrps-bootstrap 读取自动生成的 Connection Key
docker run -d --name rfrps --restart unless-stopped -v rfrps-state:/etc/rfrp \
  -p 7443:7443/tcp -p 6000:6000/tcp huchengsheng/rfrps:0.3.1
docker exec rfrps cat /etc/rfrp/.rfrps-bootstrap
```

```sh
# 方式 B：挂载上面准备好的 gateway/ 与 client/ 配置目录
docker run -d --name rfrps --restart unless-stopped \
  --mount type=bind,src="$PWD/gateway",dst=/etc/rfrp,readonly \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp huchengsheng/rfrps:0.3.1 -c /etc/rfrp/rfrps.toml

docker run -d --name rfrpc --restart unless-stopped \
  --mount type=bind,src="$PWD/client",dst=/etc/rfrp \
  huchengsheng/rfrpc:0.3.1 -c /etc/rfrp/rfrpc.toml
```

## 保存动态映射

以下步骤以分机 Compose 部署为例。编辑实际挂载的 `gateway/rfrps.toml` 和 `client/rfrpc.toml`，不要只改下载目录中的副本。若从原文件重新安装，请保留当前密钥和运行中已保存的配置。详见 [Store 配置](configuration_zh.md#持久化动态映射)。

### 单个读写目录

在挂载的 `rfrpc.toml` 顶部取消以下三行注释，并保持整个目录（而非单个文件）对 UID `65532` 可读写：

```toml
local_reload = true
dynamic_services = true
store_file = "routes.store"
```

在网关把 `allow_ports` 调整为 `["6000-6001"]`，具名账户也需授权 6001。在网关 `ports` 下增加 `- "127.0.0.1:6001:6001/tcp"`。先运行 `docker compose up -d --force-recreate gateway`，再在客户端主机运行 `docker compose up -d --force-recreate client`。重建会中断已有连接。

保留演示后端时，执行 `docker compose exec client rfrpc store add extra 6001:origin:8080`。改用 `app` 后端时，改为 `docker compose exec client rfrpc store add extra 6001:app:8080`。两条命令选一条。

### 启动时检查写权限

如果 Store 所在的配置目录是只读挂载（`:ro`），客户端启动日志会提示 `Store write check failed`。此时可单独挂一个可写命名卷 `client_state:/var/lib/rfrp`，并设 `store_file = "/var/lib/rfrp/routes.store"`。排查容器内权限可执行：

```sh
docker compose exec client id
docker compose exec client stat -c '%u:%g %a %n' /etc/rfrp
```

## WebSocket 隧道和出站代理

- **WebSocket / WSS**：在两端 `[transport]` 中同时设置 `protocol = "websocket"` 或 `"wss"`（沿用 TCP 隧道端口，见 [WebSocket 与 WSS](configuration_zh.md#websocket-与-wss)）。
- **出站代理**：在客户端 `[transport.proxy]` 配置代理地址，如有 `proxy.pass` 或自定义代理 CA，一并只读挂载进 `/etc/rfrp/`（见[出站代理](configuration_zh.md#出站代理)）。

## QUIC 隧道

在两端 `[transport]` 设置 `protocol = "quic"`，并将网关 Compose 的隧道端口改为 UDP：

```yaml
- "7443:7443/udp"
```

放通防火墙 UDP `7443` 后重建容器，用 `docker compose exec gateway rfrps ts -T quic` 确认在线（见 [QUIC 配置](configuration_zh.md#quic)）。

## UDP 映射

先确认 `target` 对应 UDP 服务。转发 UDP 业务时，除客户端配置 `type = "udp"`（见 [UDP 端口映射](configuration_zh.md#udp-端口映射)）外，还需在网关 Compose `ports` 中单独发布 `/udp` 端口：

```yaml
- "6000:6000/udp"
```

## 挂载文件

配置文件由宿主机其他用户维护时，建议显式传入 `-c /etc/rfrp/rfrps.toml`，并确保 UID `65532` 对挂载目录有执行（进入）权限、对配置文件与密钥文件有读取权限（推荐 `0600` 属主 `65532` 或 `0640` 可信组，详见[连接密钥与权限](configuration_zh.md#连接密钥与-tls)）。容器反复重启时可运行以下命令诊断：

```sh
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
```

## 本地构建镜像

在[源码仓库](usage_zh.md#从源码构建)根目录可自行构建本地镜像：

```sh
docker build --target server -t rfrps:local .
docker build --target client -t rfrpc:local .
```

测试单机 Compose 演示时可覆盖镜像变量：`RFRPS_IMAGE=rfrps:local RFRPC_IMAGE=rfrpc:local docker compose -f docs/examples/docker/compose.yaml up -d`。

## 备份挂载数据

先依次停止 `client` 和 `gateway`，再完整备份宿主机上的 `./client`、`./gateway`、`compose.yaml` 以及任何包含密钥或 `routes.store` 的 Docker 命名卷（见[离线备份原则](usage_zh.md#linux-离线备份)）。切勿在备份验证完成前运行 `docker compose down -v`。

## 维护与排查

- **开启 Web 仪表盘**：容器内 `127.0.0.1:7500` 无法直接通过 `-p` 从宿主机访问。需在 `rfrps.toml` 的 `[web]` 中配置密码与 HTTPS 证书（见[管理页面与凭据](configuration_zh.md#管理页面与凭据)）、监听 `0.0.0.0:7500`，再发布 `- "127.0.0.1:7500:7500/tcp"`。
- **多账户管理**：为不同客户端分配独立密钥与端口见[隧道账户](configuration_zh.md#隧道账户)；[压缩策略](configuration_zh.md#压缩)统一在客户端 `rfrpc.toml` 中设置。
- **版本升级**：备份后将两端镜像标签同步改为新版本（如 `:0.3.1`），先在网关、再在客户端执行 `docker compose pull && docker compose up -d`（详见[升级与回退](usage_zh.md#升级与回退)）。
- **排障思路**：先看 `docker compose logs --tail 50`，依次检查文件权限（UID `65532`）、网关 `7443` 连通性、网关端口授权及客户端容器到 `target` 的网络可达性。

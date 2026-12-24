# 使用 Docker 部署 rfrp

[中文首页](../README_zh.md) · [English](docker.md) · [配置参考](configuration_zh.md) · [直接安装](usage_zh.md#安装)

想先看到隧道转发效果，可运行[单机演示](#单机演示)。公网网关和内网应用在不同机器时，使用[分机部署](#分机部署)。示例使用 Linux 容器和 Compose v2 命令 `docker compose`。先用 `docker compose version` 确认环境。

| 角色 | Docker Hub | GitHub Container Registry |
|---|---|---|
| 网关 | [huchengsheng/rfrps](https://hub.docker.com/r/huchengsheng/rfrps) | [ghcr.io/huchengsheng/rfrps](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrps) |
| 客户端 | [huchengsheng/rfrpc](https://hub.docker.com/r/huchengsheng/rfrpc) | [ghcr.io/huchengsheng/rfrpc](https://github.com/HuChengSheng/rfrp/pkgs/container/rfrpc) |

Compose 示例默认将两端都固定为 `:0.3.1`，标签省略开头的 `v`。两个仓库都提供 Linux AMD64、ARM64、ARMv7 和 RISC-V 64 镜像。镜像入口已是对应程序，镜像名后直接写参数。

**两端都使用已发布的 v0.3.1 镜像即可。** 镜像已支持 TCP 演示、原生 UDP、持久化映射、具名账户和客户端压缩策略。Compose 会自动拉取缺少的镜像，[本地构建](#本地构建镜像)是可选步骤。

从 v0.2.0 或 v0.1.1 升级时，原生协议无法跨版本互通，请[同步升级两端](#维护与排查)。

```sh
docker run --rm huchengsheng/rfrps:0.3.1 --version
docker run --rm huchengsheng/rfrpc:0.3.1 --version
docker run --rm huchengsheng/rfrpc:0.3.1 help map
```

## 单机演示

**宿主机仅在回环地址发布 TCP 6000。** 网关与 HTTP 服务分别位于不同的 Compose 网络，只有客户端加入两个网络。HTTP 响应会经过隧道。

```text
127.0.0.1:6000 → gateway:6000 ⇄ TLS 1.3 ⇄ client → origin:8080
                           gateway:7443 ← client
```

将 [compose.yaml](examples/docker/compose.yaml)、[rfrps.toml](examples/docker/rfrps.toml) 和 [rfrpc.toml](examples/docker/rfrpc.toml) 下载到新目录。已克隆仓库时可直接在 `docs/examples/docker` 中运行 Compose 命令。启动前请检查文件内容。

```sh
mkdir rfrp-demo && cd rfrp-demo
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/rfrps.toml"
curl -fsSLO "$base/rfrpc.toml"
# Only the public templates need to be readable by the container user.
chmod 0644 rfrps.toml rfrpc.toml
docker compose config -q
docker compose config --images
docker compose up -d
curl --retry 15 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/
docker compose ps -a
docker compose exec gateway rfrps proxies -p 6000
docker compose exec gateway rfrps client --comp
docker compose exec client rfrpc status -c /etc/rfrp/rfrpc.toml
```

正常情况下 `keygen` 以 0 退出，`gateway` 变为 healthy，`client` 和 `origin` 持续运行。`web` 映射应显示 `running`，压缩策略为 `auto`。网关健康检查只验证本机管理通道，收到 HTTP 响应 `Hello through rfrp` 才能确认映射已生效且后端可达。

如果 `docker compose config --images` 显示其他版本，请检查当前终端及 `.env` 文件中的 `RFRPS_IMAGE` 和 `RFRPC_IMAGE`，移除旧的镜像覆盖设置后再启动演示。

一次性容器 `keygen` 用 32 字节随机数生成连接密钥，保存在 `keys` 卷中。网关只读挂载该卷，客户端以读写方式挂载到 `/etc/rfrp`，可在此保存映射。Compose 提供的 TOML 文件仍是只读的。演示默认关闭管理页。保留目录名或固定 Compose 项目名，以便重启时使用相同卷。`docker compose down` 会保留卷。加 `-v` 会移除密钥，需要原连接凭据时请勿使用。

如宿主机端口冲突，只改中间的数字，例如 `"127.0.0.1:16000:6000/tcp"`。容器内端口、`auth.allow_ports` 和 `services.listen` 应保持一致。要替换后端，修改客户端文件中的 `target`。改完演示配置后重建客户端容器。

```sh
docker compose up -d --no-deps --force-recreate client
docker compose logs --tail 50 gateway client
docker compose down
```

## 分机部署

在两台 Linux 主机上分别使用独立工作目录。以下命令假设 Docker 使用常规的 rootful 模式和默认 UID 映射。镜像在 `/etc/rfrp` 下以 **65532:65532** 运行。使用 rootless 模式或 UID 重映射时，按实际映射设置属主。不要把密钥写到环境变量、Compose YAML 或命令参数里。

### 1. 准备网关

网关使用 [compose.gateway.yaml](examples/docker/compose.gateway.yaml)，从空目录开始操作。TCP 7443 接收远程客户端连接，请限制来源。6000 仅供网关本机的反向代理或其他本机程序使用。

```sh
umask 077
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.gateway.yaml"
curl -fsSLO "$base/rfrps.toml"
python3 -c "import secrets; open('connection.key', 'x').write(secrets.token_urlsafe(32))"
# Transfer a copy of connection.key securely to the client host.
sudo install -d -m 0700 -o 65532 -g 65532 gateway
sudo install -m 0600 -o 65532 -g 65532 rfrps.toml connection.key gateway/
docker compose config -q
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
docker compose up -d
docker compose ps
docker compose exec gateway rfrps status
```

上述 Python 命令生成 32 字节随机数，编码为 43 个字符的无填充 URL 安全 Base64 密钥。`openssl rand -base64 32` 生成的带填充密钥适用于 `0.3.1`，会被 `0.1.1` 拒绝。请将原始密钥保存在受保护的位置。

容器只挂载 `gateway/`。修改下载的 TOML 文件后，按原属主和权限重新安装到该目录，再重建网关。若要直接对外提供应用，先配置业务认证和加密、限制访问来源，再把宿主机 6000 端口绑定到选定的接口。

### 2. 接入内网主机

内网主机使用 [compose.client.yaml](examples/docker/compose.client.yaml)。将步骤 1 安全传来的密钥放到当前目录，命名为 `connection.key`，权限设为 `0600`。**两端共用同一份密钥。**

```sh
umask 077
base=https://raw.githubusercontent.com/HuChengSheng/rfrp/v0.3.1/docs/examples/docker
curl -fsSLo compose.yaml "$base/compose.client.yaml"
curl -fsSLO "$base/rfrpc.toml"
```

安装前编辑 `rfrpc.toml` 中的已有行。把示例域名换成实际网关地址。示例中的 `origin` 仅在本机 Compose 项目内提供服务。

```toml
# At the top of the file
server = "edge.example.net:7443"
client_id = "office-a"

# In the existing [[services]] table, keep the name and listen fields.
# target = "origin:8080"
```

```sh
sudo install -d -m 0700 -o 65532 -g 65532 client
sudo install -m 0600 -o 65532 -g 65532 rfrpc.toml connection.key client/
docker compose config -q
docker compose run --rm --no-deps client verify -c /etc/rfrp/rfrpc.toml
docker compose up -d
docker compose exec client rfrpc status -c /etc/rfrp/rfrpc.toml
```

回到**网关主机**运行 `curl --retry 15 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/`。确认打通后再替换演示后端。修改下载的客户端配置后，重新安装到 `client/`，在内网主机执行 `docker compose up -d --force-recreate client`。

| 后端位置 | 客户端 `target` | 需要调整的地方 |
|---|---|---|
| 同一 Compose 服务 | `"app:8080"` | 让两者加入同一网络，使用服务名和容器端口。 |
| 内网其他设备 | `"192.168.1.50:8080"` | 确认客户端能访问该 IP，移除 `origin` 和对它的 `depends_on`。 |
| Docker 宿主机 | `"host.docker.internal:8080"` | Docker Desktop 提供该名称。Linux Engine 增加下方映射，应用还需监听容器可达的接口。 |

```yaml
# Merge into the existing client service on Linux.
services:
  client:
    extra_hosts:
      - "host.docker.internal:host-gateway"
```

客户端容器中的 `127.0.0.1` 指向容器自身。仅监听宿主机回环接口的应用通常无法从桥接网络访问。详见 [Compose 网络](https://docs.docker.com/compose/how-tos/networking/)和[端口发布](https://docs.docker.com/engine/network/port-publishing/)。

## Docker 命令行

也可以直接使用上述目录，在两台主机上分别执行对应命令。先把示例后端换成可访问的内网地址，或用 `--network` 加入应用所在网络。网关只读挂载现有配置，客户端使用读写目录，便于保存动态映射。

```sh
# Gateway host. Only the control listener accepts external clients.
docker run -d --name rfrps --restart unless-stopped \
  --mount type=bind,src="$PWD/gateway",dst=/etc/rfrp,readonly \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp \
  huchengsheng/rfrps:0.3.1 -c /etc/rfrp/rfrps.toml

# Private host. The client needs no published port.
docker run -d --name rfrpc --restart unless-stopped \
  --mount type=bind,src="$PWD/client",dst=/etc/rfrp \
  huchengsheng/rfrpc:0.3.1 -c /etc/rfrp/rfrpc.toml
```

希望自动初始化网关时，使用**新的可写命名卷**。手动配置的网关若已占用相同端口，请先停止它。自动配置的端口授权范围比示例更宽，只发布需要的端口。等首次启动完成后，在私有终端查看初始化文件，妥善保存凭据，领取后移除临时副本。

```sh
docker run -d --name rfrps-auto -v rfrps-state:/etc/rfrp \
  -p 7443:7443/tcp -p 127.0.0.1:6000:6000/tcp huchengsheng/rfrps:0.3.1
docker exec rfrps-auto cat /etc/rfrp/.rfrps-bootstrap
```

## 保存动态映射

要用 `rfrpc store` 保存动态映射，请将 `store_file` 所在目录挂载为**可读写**，并给容器用户读写和进入目录的权限。只使用静态配置文件时可以只读挂载。详见 [Store 配置](configuration_zh.md#持久化动态映射)。

### 单个读写目录

[分机部署的客户端](examples/docker/compose.client.yaml)把宿主机 `./client` 以读写方式挂到 `/etc/rfrp`。在**实际挂载的** `client/rfrpc.toml` 中找到 `[auth]` 前的以下三行并取消注释。单机演示中修改 `./rfrpc.toml` 对应的行即可。

```toml
local_reload = true
dynamic_services = true
store_file = "routes.store"
```

首次保存后，分机部署的映射文件位于宿主机的 `./client/routes.store`，单机演示则保存在 `keys` 卷。默认容器用户为 `65532:65532`。如需保护配置和密钥，可将它们只读挂载，单独为 Store 准备可写目录。

### 启动时检查写权限

设置 `store_file` 或兼容模式的 `store.path` 后，若启动日志提示目录不可写，已有的有效映射仍可使用，但无法保存修改。若文件不可读，请先修复权限再启动。

1. 在客户端的 Compose 目录中运行以下命令。若使用其他保存目录，请替换 `/etc/rfrp`。

   ```sh
   docker compose exec client id
   docker compose exec client stat -c '%u:%g %a %n' /etc/rfrp
   ```

2. 确认宿主机上的对应目录允许该用户读写和进入。移除这个挂载上的 `:ro`，或将其 `read_only` 改为 `false`。更改挂载方式不会修改宿主机上的文件属主。
3. 执行 `docker compose up -d --force-recreate client`，再用 `docker compose logs --tail 50 client` 检查警告是否消失。

如需保留只读配置，请在 Compose 顶层的 `volumes` 下声明 `client_state`，在客户端挂载 `client_state:/var/lib/rfrp`，并设置 `store_file = "/var/lib/rfrp/routes.store"`。确保容器用户能写入该卷。只写入容器自身的文件会在重建时丢失。

添加第二条映射时，在实际挂载的网关配置中将 `[auth]` 下的端口设置改为 `allow_ports = ["6000", "6001"]`，在网关 Compose 的 `ports` 列表中添加 `- "127.0.0.1:6001:6001/tcp"`。保留原有 6000 端口。在各自的 Compose 目录中执行以下命令。

```sh
# Gateway host, then client host. In the demo, run both in the same directory.
docker compose up -d --force-recreate gateway
docker compose up -d --force-recreate client
# On the client, wait until web is running before adding extra.
docker compose exec client rfrpc st web
docker compose exec client rfrpc store add extra 6001:origin:8080 --dry-run
docker compose exec client rfrpc store add extra 6001:origin:8080
docker compose exec client rfrpc store ls -j
docker compose exec client rfrpc st extra
# Check on the gateway host.
curl -fsS http://127.0.0.1:6001/
```

请挂载 Store 所在的整个目录。单独挂载 `routes.store` 可能导致保存失败。备份时一并保存映射文件和命名卷。

## WebSocket 隧道和出站代理

在两份配置中选择相同的 [WebSocket 传输](configuration_zh.md#websocket-与-wss)。WS 与 WSS 沿用 TCP 隧道端口。WSS 需要将 TLS 透传给 rfrps。按 HTTP 路径分流时，使用 `websocket` 并转发 HTTP/1.1 Upgrade。

在客户端容器的配置中设置[出站代理](configuration_zh.md#出站代理)。按需将密码文件和私有代理 CA 以只读方式挂载，例如挂载到 `/etc/rfrp/proxy.pass` 和 `/etc/rfrp/proxy-ca.pem`。客户端容器需能访问第一跳代理。设置 `source_ip` 时请填写容器内部已分配的 IP。重启后运行 `docker compose exec gateway rfrps ts` 检查会话。

## QUIC 隧道

分机部署时，在两端配置的 `[transport]` 表中设置 `protocol = "quic"`。没有该表时先添加。在网关 Compose 的 `ports` 中将 `"7443:7443/tcp"` 替换为以下条目，保留业务端口和管理页面设置。

```yaml
# Native QUIC control and work streams share this UDP port.
- "7443:7443/udp"
```

允许客户端访问网关 UDP 7443，重建两端容器后运行 `docker compose exec gateway rfrps ts -T quic`。客户端无需发布隧道端口。详见 [QUIC 配置与回滚](configuration_zh.md#quic)。

## UDP 映射

使用原生 UDP 时，两端请使用 `0.3.1`。在网关 Compose 的 `ports` 列表中加入以下条目，保留控制端口。根据实际访问范围调整宿主机 IP。

```yaml
# Only local callers can reach the forwarded UDP port.
- "127.0.0.1:6000:6000/udp"
```

客户端使用 [UDP 配置](configuration_zh.md#udp-端口映射)，确保 `target` 从容器内可达。修改 Compose 端口后执行 `docker compose up -d` 重建服务。

## 挂载文件

配置由宿主机其他用户管理时，在网关服务中写入 `command: ["-c", "/etc/rfrp/rfrps.toml"]`，客户端改用 `rfrpc.toml`。无需保存更改时可只读挂载配置目录。只读挂载仍要求服务用户能进入目录并读取文件。

如果网关反复重启，可以用相同的服务配置启动临时容器检查权限。以下命令使用分机部署示例中的网关服务，只显示用户、属主和权限，不显示凭据。

```sh
docker compose run --rm --no-deps --entrypoint id gateway
docker compose run --rm --no-deps --entrypoint stat gateway -c '%u:%g %a %n' /etc/rfrp /etc/rfrp/rfrps.toml
docker compose run --rm --no-deps gateway verify -c /etc/rfrp/rfrps.toml
```

建议使用服务用户拥有的 `0600` 文件。也可以使用 `0640` 文件和 `0750` 目录，并确保服务用户属于对应的可信用户组。已发布的 `0.1.1` 会拒绝同组或其他用户可写的连接密钥文件。`0.3.1` 对不安全的密钥权限给出警告，不自动修改挂载。系统仍需允许进程读取文件和进入目录。首次初始化需要目录可写。详见[连接密钥权限](configuration_zh.md#连接密钥与-tls)。

## 本地构建镜像

需要验证本地修改时，可在[源码仓库](usage_zh.md#从源码构建)根目录使用 Docker BuildKit 执行以下命令。分机部署时，在各主机用同一版本源码构建对应镜像，或通过自己的镜像仓库传输。

```sh
# Build each role from the same checkout.
docker build --target server -t rfrps:local .
docker build --target client -t rfrpc:local .
docker run --rm rfrps:local --version
docker run --rm rfrpc:local --version
```

源码演示使用独立 Compose 项目。若已发布版演示正占用 6000 端口，请先停止它。继续在同一终端中从仓库根目录执行以下命令。

```sh
cd docs/examples/docker
export RFRPS_IMAGE=rfrps:local RFRPC_IMAGE=rfrpc:local
export COMPOSE_PROJECT_NAME=rfrp-source-demo
docker compose config --images
docker compose up -d
curl --retry 15 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:6000/
docker compose exec gateway rfrps client --comp
docker compose exec client rfrpc -c /etc/rfrp/rfrpc.toml st -n web
```

`RFRPS_IMAGE` 同时指定网关和密钥生成容器的镜像，`RFRPC_IMAGE` 指定客户端镜像。后续命令都在同一终端执行。分机部署时，在网关主机设置 `RFRPS_IMAGE`，在内网主机设置 `RFRPC_IMAGE`，再运行 Compose。要恢复已发布版演示，先在源码演示目录中执行 `docker compose down`，再执行 `unset RFRPS_IMAGE RFRPC_IMAGE COMPOSE_PROJECT_NAME`。

## 备份挂载数据

先停客户端，再停网关，避免备份期间继续写入。[分机部署](#分机部署)时，在内网主机执行 `docker compose stop client`，在网关主机执行 `docker compose stop gateway`。按[目录备份与恢复步骤](usage_zh.md#linux-离线备份)分别复制宿主机上的 `./client` 和 `./gateway`。另存 Compose 文件以及单独挂载的密钥和证书。

[单机演示](#单机演示)把连接密钥和可选的 Store 保存在 `keys` 卷中。分离部署时 Store 也可能在 `client_state` 卷中。除 TOML 文件外，请用现有的卷备份工具保存这些数据。恢复验证完成前请保留原卷，避免执行会删除项目卷的 `docker compose down -v`。

先恢复数据，再依次启动网关和客户端。复用已有卷时保持 Compose 项目名不变。确认 UID 65532 能读取凭据、写入 Store 目录。运行 `docker compose exec gateway rfrps status` 后，通过恢复的映射发送一次实际请求。

## 维护与排查

使用[具名隧道账户](configuration_zh.md#隧道账户)时，两端请使用 `0.3.1`。每个账户的密钥仅保存到对应客户端和网关。在分机示例中，将 `office.token` 放在各自 TOML 文件旁，分别用下列配置替换原有 `[auth]` 表。网关端口发布和客户端映射保持不变。

```toml
# Gateway /etc/rfrp/rfrps.toml
[auth.users.office]
token_file = "office.token"
allow_ports = ["6000"]
```

```toml
# Client /etc/rfrp/rfrpc.toml
[auth]
name = "office"
token_file = "office.token"
```

```sh
# Run on the gateway host after both services start.
docker compose exec gateway rfrps usr office
docker compose exec gateway rfrps client -u office
```

- **管理页。** 自动生成的管理页只监听容器内 `127.0.0.1:7500`，仅映射端口无法访问。需要浏览器管理时，在网关容器内监听 `0.0.0.0:7500`，配置[账号与 HTTPS](configuration_zh.md#管理页面与凭据)，挂载匹配的证书和私钥，在网关端口列表加入 `"127.0.0.1:7500:7500/tcp"`。通过宿主机本地绑定或 SSH 隧道访问与证书匹配的域名。
- **原生模式升级。** 从 v0.2.0 或 v0.1.1 升级时，先备份配置和数据，停止全部原生客户端。将两端镜像标签都更新至 `0.3.1`，再依次启动网关和客户端。
- **压缩。** 更新镜像前请检查[配置变更](usage_zh.md#升级与回退)。`0.3.1` 只在客户端 `/etc/rfrp/rfrpc.toml` 设置[压缩策略](configuration_zh.md#压缩)，省略时默认为 `auto`。使用单机示例时，执行 `docker compose exec gateway rfrps client --comp` 可查看各映射的策略。
- **升级。** 保存配置、密钥和旧镜像版本。调整两端镜像标签，先在网关、再在内网主机运行 `docker compose pull` 和 `docker compose up -d`。检查 `rfrps proxies` 和实际请求。如需回退，恢复原标签及对应配置，保留命名卷。
- **启动异常。** 先看 `docker compose logs --tail 50`。权限报错检查挂载目录属主、文件权限和容器 UID。只读挂载需要预先准备配置，也会阻止自动写入设备续签证书。连接异常时依次检查客户端到网关的 7443、网关授权、Docker 端口发布和客户端到 `target` 的可达性。

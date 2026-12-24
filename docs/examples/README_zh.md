# rfrp 配置示例与演示

[中文首页](../../README_zh.md) · [English](README.md) · [安装指南](../usage_zh.md) · [配置参考](../configuration_zh.md)

本目录按常见场景提供可直接复制修改的模板。请先将模板复制到独立工作目录中再生成密钥或证书，不同示例会复用 `6000`、`7443` 等端口，请分开运行。

## 选择配置模板

| 场景 | 示例文件 | 对应说明 |
|---|---|---|
| 基础单条 TCP / UDP 映射 | [rfrps.toml](rfrps.toml) · [rfrpc.toml](rfrpc.toml) | [生成密钥与启动步骤](../configuration_zh.md#运行示例) |
| Docker Compose 部署 | [单机体验](docker/compose.yaml) · [服务端](docker/compose.gateway.yaml) · [客户端](docker/compose.client.yaml) | [Docker 部署指南](../docker_zh.md) |
| 同端口同时映射 TCP + UDP | [gateway.toml](dual/gateway.toml) · [client.toml](dual/client.toml) · [demo.py](dual/demo.py) | [运行本机演示](#运行本机演示) |
| HTTP 按域名分流与分片配置 | [网关](split/gateway.toml) · [客户端](split/client.toml) · [路由](split/rules/http.toml) · [站点](split/rules/site.toml) · [HTTP 桥接](split/rules/bridge.toml) | [共享 HTTP/HTTPS 端口](../configuration_zh.md#共享-http-和-https-端口) · [分片与环境变量](../configuration_zh.md#分片配置与环境变量) |
| 多客户端账户（Token + mTLS） | [rfrps.toml](accounts/rfrps.toml) · [office.toml](accounts/office.toml) · [home.toml](accounts/home.toml) | [隧道账户](../configuration_zh.md#隧道账户) · [混合认证](../configuration_zh.md#token-与-mtls-混合示例) |
| 设备证书授权（独立 mTLS） | [rfrps.toml](mtls/rfrps.toml) · [rfrpc.toml](mtls/rfrpc.toml) | [设备授权](../configuration_zh.md#设备授权) |
| OIDC 身份认证 | [rfrps.toml](oidc/rfrps.toml) · [rfrpc.toml](oidc/rfrpc.toml) | [OIDC 配置](../configuration_zh.md#原生-oidc-和外部凭据命令) |
| 私有服务（网关不开公网端口） | [gateway.toml](private/gateway.toml) · [provider.toml](private/provider.toml) · [access.toml](private/access.toml) | [私有 TCP 与 UDP](../configuration_zh.md#私有-tcp-和-udp) |
| 虚拟组网（Linux TUN） | [gateway.toml](vnet/gateway.toml) · [provider.toml](vnet/provider.toml) · [access.toml](vnet/access.toml) | [虚拟网络](../configuration_zh.md#虚拟网络) |
| 标准 OpenSSH `ssh -R` 接入 | [gateway.toml](ssh/gateway.toml) · [routes.toml](ssh/routes.toml) · [access.toml](ssh/access.toml) | [SSH 反向转发](../configuration_zh.md#ssh-反向转发) |
| 对接官方 frp（`--mode frp`） | [frps.toml](frp/frps.toml) · [frpc.toml](frp/frpc.toml) | [frp 兼容模式](../frp_zh.md#在一台机器上试通) · [更多代理示例](../frp-examples_zh.md) |
| Linux systemd 后台服务 | [rfrp@.service](rfrp@.service) | [systemd 部署步骤](../usage_zh.md#linux-后台运行) |
| Rust 嵌入式 SDK | [客户端示例](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/client/examples) · [服务端示例](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/server/examples) | [客户端 SDK 文档](https://github.com/HuChengSheng/rfrp/blob/main/sdk/rust/client/README_zh.md) |

## 运行本机演示

只需 Python 3.9+（无需安装第三方依赖），脚本会在本机 `127.0.0.1` 自动生成临时密钥、启动测试后端与 `rfrps`/`rfrpc`，依次验证 **TCP 转发、UDP 回显、Store 在线增删映射**，测试完成后自动清理临时目录。

**从发行包运行。** 解压 [v0.3.1 发布包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1) 后进入含 `rfrps` 和 `rfrpc` 的目录。发布包未附带 `docs/`，请先下载同版本示例。

```sh
git clone --depth 1 --branch v0.3.1 https://github.com/HuChengSheng/rfrp.git rfrp-examples
python3 rfrp-examples/docs/examples/dual/demo.py --bin-dir .
```

**从源码运行。** [编译完成](../usage_zh.md#从源码构建)后，从仓库根目录直接执行。

```sh
python3 docs/examples/dual/demo.py --bin-dir target/release
```

> Windows 下将 `python3` 替换为 `py -3`。运行前请确认本机 `127.0.0.1` 的 TCP `7443 / 6000 / 6001 / 8080` 与 UDP `6000 / 8080` 未被占用。看到 `Demo complete` 即代表全部验证通过。

## 三步跑通最简配置模板

从仓库根目录执行。用发行包时，先进入上一步克隆的 `rfrp-examples` 目录。确保 `rfrps`、`rfrpc` 和 OpenSSL 在 `PATH` 中。以下命令在仓库外新建私有目录。

```sh
umask 077
mkdir -m 700 ../rfrp-local && cp docs/examples/rfrps.toml docs/examples/rfrpc.toml ../rfrp-local/ && cd ../rfrp-local || exit 1
openssl rand -base64 32 > connection.key
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

在 `rfrp-local` 目录的不同终端中启动测试应用、网关和客户端，然后在第四个终端验证响应。只将 `public/` 作为 HTTP 服务目录，避免暴露密钥。

```sh
# Terminal 1
mkdir public && printf 'Hello through rfrp\n' > public/index.html
python3 -m http.server 8080 --bind 127.0.0.1 --directory public
```

```sh
# Terminal 2
rfrps -c rfrps.toml
```

```sh
# Terminal 3
rfrpc -c rfrpc.toml
```

```sh
# Terminal 4
curl -fsS http://127.0.0.1:6000/
```

分机部署时，网关 `listen` 用本机 IP 加端口，`proxy_bind` 用本机 IP。客户端 `server` 才能使用网关 DNS 名或 IP 加端口。详见[分机部署修改表](../configuration_zh.md#将示例改为两台主机)。

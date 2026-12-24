# rfrp 示例与演示

[中文首页](../../README_zh.md) · [English](README.md) · [从源码构建](../usage_zh.md#从源码构建) · [配置参考](../configuration_zh.md)

下载适合当前平台的 [v0.3.1 发行压缩包](https://github.com/HuChengSheng/rfrp/releases/tag/v0.3.1)。v0.3.1 与 v0.2.0、v0.1.1 的原生协议不兼容，请[同步升级两端](../usage_zh.md#升级与回退)。[frp 兼容模式](../frp_zh.md)使用单独的配置。将密钥和运行数据放在本目录以外的私有工作目录。

## 运行本机演示

使用 Python 3.9 或更高版本，无需安装第三方包、准备后端服务或预先生成密钥。解压后进入包含 `rfrps` 和 `rfrpc` 的目录，获取同版本示例并运行演示。

```sh
git clone --depth 1 --branch v0.3.1 https://github.com/HuChengSheng/rfrp.git rfrp-examples
python3 rfrp-examples/docs/examples/dual/demo.py --bin-dir .
```

Windows 将 `python3` 换成 `py -3`。若[从源码构建](../usage_zh.md#从源码构建)，在仓库根目录执行 `python3 docs/examples/dual/demo.py --bin-dir target/release`。通过 Docker 导出 Linux 程序时，可在匹配的 Linux 系统上指定 `--bin-dir out`。

| 步骤 | 如何核对 |
|---|---|
| 1. 建立连接 | [网关](dual/gateway.toml)只允许 `office` 账户登录。[客户端](dual/client.toml)名为 `workstation-01`。检查演示输出中的 `TLS` 和 `MUX` 均为 `true`。 |
| 2. 转发数据 | 用 TCP 6000 访问 HTTP 服务，用 UDP 6000 测试回显。两个后端都监听本机 8080。 |
| 3. 在线修改 | 客户端通过 Store 增加 TCP 6001，验证请求后撤销它，确认原来的两条映射仍在。 |
| 4. 退出 | 看到 `Demo complete` 时，演示进程已停止，临时工作目录已移除。 |

[演示脚本](dual/demo.py)只监听 IPv4 回环地址。请先确认 TCP 7443、6000、6001、8080 以及 UDP 6000、8080 空闲。其他示例使用相同端口时请分开运行。脚本不会改写你的工作配置。

### 手动查看运行状态

将 `dual/gateway.toml` 和 `dual/client.toml` 复制到新建的私有目录。安装 OpenSSL，将两端程序加入 `PATH`。客户端需要目录写入权限才能保存映射。

**核对连接方式。** 在 v0.3.1 中，`web` 使用独立连接，UDP 服务使用复用连接。运行 `rfrps ts`，确认显示 `WORK=mixed`。

在该目录的类 Unix 终端执行以下命令。

```sh
umask 077
set -C
openssl rand -base64 32 > office.key
rfrps verify -c gateway.toml
rfrpc verify -c client.toml
```

分终端启动 `rfrps -c gateway.toml` 和 `rfrpc -c client.toml`。按[运行示例](../configuration_zh.md#运行示例)准备 8080 上的 HTTP 后端，再开一个终端执行下列命令。验证 UDP 时可复用[回显示例](../configuration_zh.md#私有-tcp-和-udp)，把访问端的目标端口从 16000 改为 **6000**。

```sh
rfrps usr office
rfrps proxy -u office --comp
rfrpc -c client.toml st -n web -j
curl -fsS http://127.0.0.1:6000/
# Start with an empty Store. The file is separate from client.toml.
rfrpc store add extra 6001:8080 --if-revision 0 -c client.toml
curl -fsS http://127.0.0.1:6001/
rfrpc store rm extra --if-revision 1 -c client.toml
rfrpc store ls -c client.toml -j
```

再次运行时，先用最后一条查询命令查看 `revision`，再按当前值调整两次写入的版本号。用 `rfrpc stop -c client.toml` 停止客户端，在网关和后端终端分别按 Ctrl+C 退出。

## 选择配置样例

| 场景 | 配置文件 | 操作说明 |
|---|---|---|
| 一条 TCP 映射 | [rfrps.toml](rfrps.toml) · [rfrpc.toml](rfrpc.toml) | [生成密钥并验证 HTTP](../configuration_zh.md#运行示例) |
| HTTP 域名分流 | [网关](split/gateway.toml) · [客户端](split/client.toml) · [路由](split/rules/http.toml) · [服务](split/rules/site.toml) | [分片与变量](../configuration_zh.md#分片配置与环境变量) |
| 复用 HTTP 源站连接 | 将[客户端](split/client.toml)中的 `rules/site.toml` 换为 [`rules/bridge.toml`](split/rules/bridge.toml) | [HTTP 桥接](../configuration_zh.md#http-桥接) |
| Token 与双向 TLS 共用入口 | [网关](accounts/rfrps.toml) · [office](accounts/office.toml) · [home](accounts/home.toml) | [混合认证](../configuration_zh.md#token-与-mtls-混合示例) |
| 证书设备授权 | [网关](mtls/rfrps.toml) · [客户端](mtls/rfrpc.toml) | [签发证书](../configuration_zh.md#设备授权) |
| 对接已有 OIDC 身份服务 | [网关](oidc/rfrps.toml) · [客户端](oidc/rfrpc.toml) | [签发方、受众和凭据来源](../configuration_zh.md#原生-oidc-和外部凭据命令) |
| 私有 TCP 和 UDP | [网关](private/gateway.toml) · [提供端](private/provider.toml) · [访问端](private/access.toml) | [不开放公网业务端口](../configuration_zh.md#私有-tcp-和-udp) |
| 虚拟网络 | [网关](vnet/gateway.toml) · [提供端](vnet/provider.toml) · [访问端](vnet/access.toml) | [TUN 使用条件](../configuration_zh.md#虚拟网络) |
| SSH 反向转发 | [网关](ssh/gateway.toml) · [路由](ssh/routes.toml) · [访问端](ssh/access.toml) | [OpenSSH 和公钥](../configuration_zh.md#ssh-反向转发) |
| Docker Compose | [单机](docker/compose.yaml) · [网关](docker/compose.gateway.yaml) · [客户端](docker/compose.client.yaml) | [镜像与持久化](../docker_zh.md) |
| 替换现有 frp 的一端 | [frps.toml](frp/frps.toml) · [frpc.toml](frp/frpc.toml) | [frp v0.72.0 与 TLS](../frp_zh.md#在一台机器上试通) · [更多映射示例](../frp-examples_zh.md) |
| 在 Rust 中嵌入客户端或网关 | [客户端](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/client/examples) · [网关](https://github.com/HuChengSheng/rfrp/tree/v0.3.1/sdk/rust/server/examples) | [运行 v0.3.1 SDK 示例](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/sdk/rust/client/README_zh.md) |

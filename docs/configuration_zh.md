# 原生模式配置参考

[中文首页](../README_zh.md) · [English](configuration.md) · [使用指南](usage_zh.md) · [frp 配置](frp_zh.md)

通过[两条命令快速启动](../README_zh.md#快速开始)可以直接生成可用的 TOML。下面提供一对**仅监听回环地址**的完整配置，适合在同一台机器测试。两端的认证方式与 TLS 设置需要匹配。

## 配置文件选择

- `-c FILE` 指定已有文件。不指定路径时，在当前工作目录查找与程序同名的 `.toml`、`.yaml`、`.yml` 或 `.json` 文件。存在多个候选时需用 `-c` 明确选择。
- 仅缺少配置时才初始化。文件为空、无权读取或格式错误时保留原文件。在 Unix 上，请使用自己或 root 拥有且其他用户无法写入的目录。
- 配置中的凭据、证书文件路径相对于配置文件解析。快捷命令的 `--key-file` 保存解析后的路径，应选择重启后仍然存在的文件。
- 自动生成格式为 TOML。YAML 和 JSON 可以通过 `-c` 加载，修改时直接编辑原文件。快捷命令覆盖映射及 `--save` 只支持 TOML。

## 网关

在新的私有目录中操作。使用安装了 Python 3 的类 Unix 终端，在启动前**只生成一次**密钥。下面的命令会覆盖同名文件。分机部署时通过可信渠道把同一份密钥交给客户端。

```sh
umask 077
python3 -c "import secrets; print(secrets.token_urlsafe(32))" > connection.key
```

保存为 `rfrps.toml`。此示例的控制端口和映射端口都只供本机访问。其他机器上的客户端要接入时，修改 `listen` 中的地址。映射端口需要对外服务时，单独修改 `proxy_bind`。

```toml
mode = "native"
listen = "127.0.0.1:7443"
proxy_bind = "127.0.0.1"

[auth]
method = "token"
token_file = "connection.key"
allow_ports = ["6000", "6010-6015"]

[transport]
encryption = "required"
compression = "auto"
pool_count = 4
```

| 配置 | 说明 |
|---|---|
| `listen` | 控制连接与工作连接的监听地址，默认 `0.0.0.0:7443`。 |
| `proxy_bind` | 映射入口的监听地址，默认所有 IPv4 接口。只需本机反向代理访问时可设为 `127.0.0.1`。 |
| `auth.allow_ports` | 字符串数组，支持单个端口和包含起止值的范围。生成配置允许 1024 至 65535，空列表全部拒绝。不能使用控制端口、正在使用的仪表盘端口和已占用端口。 |
| `transport.pool_count` | 每个客户端允许的预备工作连接上限，默认 4，取值 0 至 16。 |

## 客户端

在密钥文件旁保存为 `rfrpc.toml`。分机部署时修改 `server` 为客户端可达的网关地址，`target` 从客户端所在机器解析。

```toml
mode = "native"
server = "127.0.0.1:7443"
client_id = "studio"
local_status = true
local_reload = true
dynamic_services = true

[auth]
method = "token"
token_file = "connection.key"

[transport]
compression = "auto"
pool_count = 1

[[services]]
name = "web"
type = "tcp"
listen = ":6000"
target = "127.0.0.1:8080"
```

| 配置 | 说明 |
|---|---|
| `client_id` | Token 模式下的稳定标识。每个同时在线的客户端应有独立 ID，长度 1 至 64 个 ASCII 字母、数字、点、下划线或连字符。仅凭 ID 无法取得权限。 |
| `local_status` | 允许本机查询状态，默认开启。 |
| `local_reload` | 允许本机重载，需要开启本机状态查询。快捷启动保存新配置时会启用。 |
| `dynamic_services` | 允许重载时增删服务，需要开启本机重载。 |
| `transport.pool_count` | 客户端请求的预备工作连接数，默认 1，受网关上限约束。 |
| `services` | 每个会话最多 64 条服务，名称和网关端口各自唯一。每条映射单独写一个 `[[services]]` 表。 |
| `services.listen` | 向网关申请的 TCP 端口，例如 `":6000"`。 |
| `services.target` | 客户端可访问的目标地址，例如 `"127.0.0.1:8080"`。IPv6 使用 `"[::1]:8080"`。 |

先检查两份配置，再分终端运行 `rfrps` 和 `rfrpc`。校验命令检查本地文件，端口是否可用、对端凭据是否匹配要在运行时确认。

```sh
rfrps verify -c rfrps.toml
rfrpc verify -c rfrpc.toml
```

## 连接密钥与 TLS

- `auth.token` 和 `auth.token_file` 二选一。自动生成的 Connection Key 由 32 字节安全随机数编码为 43 个无填充的 Base64URL 字符。在 Unix 上，密钥文件或含有明文密钥的配置仅允许属主访问，例如用 `chmod 600` 限制权限。不要提交密钥。
- 原生 Token 模式的控制连接和工作连接均要求 TLS 1.3，双方使用绑定到当前 TLS 连接的 SCRAM-SHA-256-PLUS 验证共享密钥。持有同一密钥的客户端共享信任范围与端口权限。轮换密钥时更换两端凭据并重启。
- Token 模式下省略 `[tls]`，网关会在内存中生成 90 天有效的证书和私钥，每小时检查一次，剩余 30 天时轮换。重启会重新签发。客户端不保存证书或指纹，换证不影响连接密钥。
- 如需按设备独立授权，使用双向 TLS。查看 `rfrps id init --help`、`rfrpc id req --help` 和 `rfrps id issue --help`。CA 私钥由签发方保管。设备授权配置与原生 Token 配置分开使用。

### 自行提供网关证书

在网关配置末尾加入下表，提供有效的证书和匹配的私钥。

```toml
[tls]
mode = "file"
cert_file = "gateway.crt"
key_file = "gateway.key"
```

客户端将 `server_name = "gateway.example.com"` 放在配置根级别、所有表头之前，使用证书覆盖的名称。在末尾追加下表，指定可信证书或签发 CA 文件。

```toml
[tls]
mode = "file"
ca_file = "gateway.crt"
```

使用公共 CA 时，将 `ca_file` 替换为 `use_system_ca = true`。两端都要选择 file 模式。更新这种模式的文件后重启对应端，自动证书定时器不会改写用户文件。

## 压缩

`transport.compression` 可选 `"auto"`、`"on"` 和 `"off"`，每条服务可通过自身的 `compression` 覆盖客户端设置。双方均为 auto 时，只有标注了 `compressible = true` 的服务才会压缩。已压缩内容或混有敏感信息的数据建议保留默认设置。两端强制开启与强制关闭冲突时注册失败。网关强制压缩时也会拒绝未标注可压缩的自动服务。

## 管理页面与凭据

在网关上打开 `/` 或 `/console/`，使用管理账号和密码登录。右上角账号菜单可以退出登录。勾选“记住用户名”只保存用户名。会话过期后重新登录即可返回原来的页面。默认只创建 `admin`。管理员另行配置的只读账号也使用同一张登录表单。

默认会话从登录起有效 12 小时，自动刷新不会延长有效期。可在原有 `[web]` 表内添加 `session_minutes = 720`，单位为分钟，范围 1 至 10080。兼容模式下使用 rfrps 扩展字段 `webServer.rfrpSessionMinutes`。网关重启后所有会话失效。浏览器会话只用于控制台 API，原有管理脚本仍可使用 HTTP Basic 认证。

使用反向代理时保留原始 Host、协议和 Origin 请求头。远程访问时，代理和网关之间也应使用 HTTPS。同一来源一分钟内连续提交 8 次错误凭据后，请等待一分钟再尝试。

自动生成的配置包含 `[web]` 表，默认 `enabled = true`、`listen = "127.0.0.1:7500"`、`user = "admin"`，以及带盐的 Argon2id `password_hash`。本页的手写示例省略该表，启动时不开放管理页。首次初始化也可使用 `rfrps --no-web`。

仪表盘独立认证。对使用自动生成密码哈希的 TOML，可在本机运行 `rfrps admin reset -c rfrps.toml` 后重启网关。非交互环境从 `.rfrps-admin-reset` 取回密码。需要远程管理时，配置独立的 `web.cert_file` 和 `web.key_file` 启用 HTTPS，设置登录凭据并限制访问范围。隧道使用的临时证书与 Web 证书分开。

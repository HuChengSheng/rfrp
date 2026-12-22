# 安全政策

[English](https://github.com/HuChengSheng/rfrp/blob/main/SECURITY.md) · [项目介绍](https://github.com/HuChengSheng/rfrp/blob/main/README_zh.md)

**[通过 GitHub 私下报告安全漏洞](https://github.com/HuChengSheng/rfrp/security/advisories/new)**。请勿在公开的 Issue、讨论或拉取请求中披露漏洞细节。

## 支持版本

| 版本 | 安全支持 |
|---|---|
| `0.3.x` | 提供安全支持，建议使用该系列最新补丁版本。 |
| `0.2.x` | 提供安全支持，建议使用该系列最新补丁版本。 |
| `0.1.x` | 已停止维护，请参阅[升级指南](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage_zh.md#升级与回退)。 |
| `main` | 接受开发版本的漏洞报告，请注明提交 ID。 |

## 报告范围

如果发现可能影响 `rfrpc`、`rfrps`、管理仪表盘、Rust SDK 或本项目分发的软件包与镜像的安全问题，请私下报告。原生模式和 frp 兼容模式均在范围内。典型问题包括未经授权访问私有服务、绕过账户限制映射端口、凭据泄露和远程触发进程崩溃。

如果不确定问题是否影响安全，请先使用私密报告。一般故障和使用问题可以提交到 [GitHub Issues](https://github.com/HuChengSheng/rfrp/issues)。

## 建议提供的信息

- 受影响的组件与版本、操作系统、CPU 架构及安装方式。混合部署时请注明两端使用的程序及版本。
- 运行模式、传输协议、认证方式和复现所需的权限。
- 在自己控制的隔离环境中复现问题所需的最小配置与步骤，以及预期行为、实际结果和可能受影响的用户。
- 有助于定位问题的日志片段或截图。请使用测试数据，并用占位符替换敏感信息及身份标识。

请勿发送生产配置文件、连接密钥、Token、私钥、密码或会话 Cookie。提交附件前请移除内网地址和客户数据。已经泄露的凭据应及时撤销或更换。

## 协调披露

请在私密报告中与维护者确认复现条件、受影响版本、缓解措施及修复方案，并在公开技术细节前协商披露日期。漏洞确认后，维护者可通过 [GitHub 安全公告](https://github.com/HuChengSheng/rfrp/security/advisories) 发布升级和临时处置说明。如希望匿名，请在报告中注明。

# 参与 rfrp 开发

[English](CONTRIBUTING.md) · [社区行为准则](CODE_OF_CONDUCT.md#社区行为准则)

欢迎使用中文或英文提交 Issue 和 PR。修正文档、提供简短示例、反馈可复现的问题，都是有价值的贡献。

## 反馈问题或提出建议

先[搜索已有 Issue](https://github.com/HuChengSheng/rfrp/issues)。如果已有相同问题，请在原帖补充新信息。也可以[报告缺陷、提出功能建议或咨询使用问题](https://github.com/HuChengSheng/rfrp/issues/new/choose)。

发布前请从日志、截图和配置中移除凭据、连接密钥及个人信息。疑似安全漏洞请[私下报告](https://github.com/HuChengSheng/rfrp/security/advisories/new)，详见[安全政策](SECURITY_zh.md)。

## 提交 PR

1. 没有写入权限时，先 Fork 仓库。从最新的 `main` 创建开发分支。所有进入 `main` 的改动都要经过 PR，维护者也一样。
2. 一个 PR 尽量只解决一个问题。小修复可以直接提 PR。涉及重大功能或协议调整时，建议先开 Issue 讨论使用场景。
3. 验证受影响的功能。如果使用方式发生变化，请同步更新示例和中英文文档。
4. 向 `main` 提交 PR，简要说明改动原因和验证方法，并勾选 AI 参与程度。欢迎使用 AI 辅助开发。提交者需要审核全部改动，并能解释其作用。

## 构建与测试

准备工作见[从源码构建](docs/usage_zh.md#从源码构建)。客户端和网关分别在 `client/`、`server/`，共享 Rust 代码在 `libs/`，嵌入式 SDK 在 `sdk/rust/`，管理页面在 `web/`。

```sh
cargo build --locked --workspace --bins
cargo test --locked -p rfrp-config
```

把 `rfrp-config` 换成你修改的包名。修复缺陷时尽量补充回归测试。修改管理页面后，请在 Docker 可用的环境中运行 `make web`，一并提交 `server/src/dashboard/assets/` 的构建结果。界面有变化时请附截图。

## 设计原则

遵循 Rust 惯用写法，保持设计简单。提供安全的默认配置，妥善处理异常并确保资源能被释放。让常用场景尽量少配置。优化性能时，请在相同负载和配置下提供改动前后的测量结果。

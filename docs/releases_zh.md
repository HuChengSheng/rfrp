# 版本发布与分发

[English](releases.md) · [发布工作流](../.github/workflows/release.yml) · [GitHub Releases](https://github.com/HuChengSheng/rfrp/releases)

## 选择安装包

从已发布版本下载与操作系统和 CPU 相符的压缩包，核对 `rfrp_sha256_checksums.txt` 中对应的 SHA-256 摘要。压缩包包含客户端、网关、文档和许可证，Linux 包还提供 `rfrp-backup`。按[快速开始](../README_zh.md#快速开始)生成自己的配置和凭据。

| 系统 | 架构后缀 | 格式 |
|---|---|---|
| Linux | `amd64`、`arm64`、`arm`、`arm_hf`、`riscv64`、`loong64`、`mips_hf`、`mipsle_hf`、`mips64`、`mips64le` | tar.gz |
| Windows | `amd64`、`arm64` | zip |
| macOS（darwin） | `amd64`、`arm64` | tar.gz |
| FreeBSD、OpenBSD | `amd64` | tar.gz |
| Android | `arm64`（API 28，命令行程序） | tar.gz |

[构建矩阵](../packaging/release.py)参照 [frp v0.72.1](https://github.com/fatedier/frp/releases/tag/v0.72.1) 的系统和 CPU 组合，具体可下载文件以各版发布页为准。Linux 包依赖 glibc 和 libgcc，LoongArch 使用 Debian 13 构建环境，其余使用 Debian 12。旧版 glibc 或 musl 系统可能需要自行构建。ARM 的 `arm` 为 ARMv5TE 软浮点，`arm_hf` 为 ARMv7 硬浮点。**32 位 MIPS 使用硬浮点 ABI**，与 frp 的软浮点包有差异。MIPS64 使用 N64 ABI。MIPS 使用固定日期的 Rust nightly 和 rust-src。MIPS64 构建仅在临时副本中修正 libc 0.2.191 重复的 MIPS32 条件，升级 libc 前请复核这项适配。

## 从 GitHub 下载 Linux 安装包

稳定版在 GitHub Releases 中直接提供 4 个 x86_64 安装包，均列入 SHA-256 校验清单。Debian 12 环境构建 `rfrpc` 和 `rfrps` 两个 DEB，Rocky Linux 9 环境构建两个 EL9 RPM。每个包自带 `rfrp-backup`，支持单独或同机安装。安装前请核对下载文件。

以 0.1.0 版客户端为例，下载后根据系统选择一条命令，并替换为实际版本号。安装网关时，将文件名中的 `rfrpc` 换成 `rfrps`。

```sh
# Debian 12
sudo apt install ./rfrpc_0.1.0-1_amd64.deb

# Rocky Linux 9
sudo dnf install ./rfrpc-0.1.0-1.el9.x86_64.rpm
```

## 签名软件源

[软件源首页](https://huchengsheng.github.io/rfrp/)提供最新稳定版。首个稳定版发布前，签名索引为空。先安装 curl、GnuPG 和 CA 证书，再下载公钥，核对**完整指纹** `D6CD 8E87 06D0 6A86 A64C 725B D13C C525 645B 23AD`。若指纹不一致，请停止安装。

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

### 维护软件源

稳定版发布后，[Linux repositories](../.github/workflows/repository.yml) 会校验 GitHub 上的四个安装包，签名后将最新快照部署到 GitHub Pages。在 `main` 上手动运行时，保持 **bootstrap** 关闭即可根据最高稳定版本重建。只有在首个稳定版发布前才能初始化空索引。

Pages 发布源选择 GitHub Actions。将 ASCII 格式的签名私钥保存在 `package-signing` 环境密钥 `REPOSITORY_SIGNING_KEY` 中，限制为仅允许 `main` 和发布标签部署。当前密钥于 2029-12-16 到期。请提前更换[公钥](../packaging/rfrp.asc)，更新中英文指纹，并通知用户导入新公钥。

## Docker 镜像

发布后可以拉取 `ghcr.io/huchengsheng/rfrpc:<版本号>` 和 `ghcr.io/huchengsheng/rfrps:<版本号>`。镜像版本号不带开头的 `v`。两个镜像复用 Linux AMD64、ARM64、ARMv7、RISC-V 64 发布包中的程序。默认使用 UID 65532 和工作目录 `/etc/rfrp`。请分别挂载[持久化配置卷](usage_zh.md#docker)，部署时建议固定版本或镜像摘要。

客户端和网关镜像均自带 `rfrp-backup`。可通过 `docker exec rfrps rfrp-backup --help` 或 `docker exec rfrpc rfrp-backup --help` 查看用法。执行离线备份时，请先停止相应服务，再用同一镜像启动独立容器，挂载原配置卷，并指定 `--entrypoint rfrp-backup`。

## 维护者发布步骤

1. 同步更新 `client/Cargo.toml`、`server/Cargo.toml`、`backup/Cargo.toml` 的版本和 Cargo.lock。若调整了前端，运行 `make web` 后一起提交内嵌资源。
2. 在 **Actions → Release → Run workflow** 选择目标分支进行试构建。手动运行只构建和校验各平台压缩包、生成校验清单、组装镜像并检查 AMD64 入口程序，不对外发布。打标签前请检查所有平台任务的结果。
3. 推送与三个包版本匹配的标签，例如 `v0.1.0`。建议限制发布标签的推送权限。推送标签会重新构建。17 份平台包全部通过检查后，工作流创建 GitHub Release 草稿，上传文件并推送两个带版本号的镜像，再公开 Release。已公开的 Release 受到覆盖保护。若中途失败，可能保留草稿或部分镜像，检查后可在原标签运行记录中重试失败的任务。
4. 稳定版附带 4 个 Linux 安装包和离线源包。最新稳定版同步更新两个镜像的 `latest`。预发布标签如 `v0.2.0-rc.1` 生成 GitHub 预发布版本和对应的镜像版本，跳过 DEB、RPM、签名软件源和 crates.io，不更新 `latest`。
5. GitHub 需允许 Actions 写入仓库内容和 Packages。发布任务使用内置令牌。首次推送后，请确认两个 [GitHub Container Registry 包](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry)的可见性，再提供匿名拉取说明。

## 发布 Rust SDK

应用开发者按需使用 [rfrp-client](../sdk/rust/client/README_zh.md) 或 [rfrp-server](../sdk/rust/server/README_zh.md)。[打包脚本](../packaging/sdk.py)在临时工作区内准备两个 SDK 和 13 个实现依赖包。源码中的清单保留 `publish = false`，防止误发命令行程序和本地路径依赖。打包时，内部依赖使用精确版本，随项目维护的模板库改用项目专属包名。正式发布会向 crates.io 公开全部 15 个包，应用只需直接依赖对应的 SDK。

1. 打标签前，将脚本列出的非 vendor 包版本与发布版本对齐，更新 Cargo.lock。进入 **Actions → Rust SDK → Run workflow**，保持 **publish** 未选中。工作流会编译示例和文档、模拟 Cargo 发布，并将核验过的包保存为 `sdk-crates`。首次上传前请核对包名和内容。
2. 准备正式上传时，在 GitHub 创建 `crates-io` 环境，限制为受保护的发布标签。将 [crates.io API 令牌](https://crates.io/settings/tokens)保存为环境密钥 `CARGO_REGISTRY_TOKEN`。首次上传需要创建这些包的权限，后续更新建议缩小令牌权限。确认就绪后再把 Actions 仓库变量 `SDK_PUBLISH_ENABLED` 设为 `true`。
3. 稳定版在 GitHub 上公开后会触发 [SDK 工作流](../.github/workflows/sdk.yml)。手动补发时选择同一稳定版标签，并勾选 **publish**。流程会核对 Release 状态和提交。只做验证时保持发布开关关闭。即使 crates.io 上传失败，GitHub 上的安装包也会保留。
4. 若只上传了部分包，先检查已发布版本，等待索引更新或限流解除后再重试。重试时跳过摘要一致的已发布包，遇到摘要不同的同版本包则停止。内容有变更时需使用新版本号。

## 可选的 Open Build Service 分发

[OBS 工作流](../.github/workflows/obs.yml)默认关闭。稳定版仍会生成 `rfrp_<版本号>_obs.tar.gz`，包含 RPM spec、Debian .dsc、Debian 打包文件和两种格式共用的源码归档。源码包含锁定的 Cargo 依赖和内嵌控制台。目标系统离线构建 `rfrpc` 和 `rfrps` 两个主包，分别提供 DEB 和 RPM 格式。安装任一主包即可使用 `rfrp-backup`，安装时不自动启动服务或创建凭据。

两个包各自携带一份备份工具。同机安装时，系统的 alternatives 机制默认选择网关包提供的版本。升级可直接覆盖安装，无需先卸载。移除其中一个包后，另一份备份工具仍可使用。

1. 在 [OBS](https://build.opensuse.org/) 创建专用项目和名为 `rfrp` 的空软件包。选择可提供 Rust 1.95 或更新版本及相应 Cargo 的 Debian、Ubuntu 或 RPM 构建仓库，先启用 x86_64，具备构建节点和依赖后再启用 aarch64。仅对计划开放的仓库配置签名和发布。
2. 在 **Settings → Secrets and variables → Actions** 中设置仓库变量 `OBS_PROJECT`，值为完整项目名，如 `home:alice:rfrp`。将具备该包写入权限的专用账号凭据保存为仓库密钥 `OBS_USER` 和 `OBS_PASSWORD`。最后将仓库变量 `OBS_ENABLED` 设为 `true`。
3. 在 `main` 上手动运行 **Open Build Service**，填写已公开的稳定版标签。工作流会拒绝预发布版本、版本回退和包含无关文件的包。将 `OBS_ENABLED` 改为 `false` 即可停止后续提交。
4. 提交成功仅代表 OBS 接收了源码。各系统的构建结果、仓库地址、签名与密钥指纹需要在 OBS 上核实后再对外提供。

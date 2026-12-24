"""Tag-only publisher. Upload archives to a draft before exposing versioned images."""
import json
import os
import re
import subprocess

from release import OUT, PLATFORMS, linux_packages, matrix, required, run, version


def downloads(repo, v):
    base = f"https://github.com/{repo}/releases/download/v{v}/"
    rows = []
    seen = set()

    def row(os_name, platform, *arches):
        links = []
        for arch in arches:
            name = f"{platform}_{arch}"
            seen.add(name)
            ext = "zip" if platform == "windows" else "tar.gz"
            links.append(f"[{arch}]({base}rfrp_{v}_{name}.{ext})")
        rows.append(f"| {os_name} | {' · '.join(links)} |")

    row("Linux", "linux", "amd64", "arm64")
    row("Windows", "windows", "amd64", "arm64")
    row("macOS", "darwin", "arm64", "amd64")
    if "-" not in v:
        for label, fmt in (("Debian 12 · amd64", "deb"), ("EL9 · x86_64", "rpm")):
            links = [f"[{role}.{fmt}]({base}{path})" for role, path in linux_packages(v, fmt).items()]
            rows.append(f"| {label} | {' · '.join(links)} |")
    row("FreeBSD", "freebsd", "amd64", "arm64")
    row("OpenBSD", "openbsd", "amd64", "arm64")
    row("Android", "android", "arm64")
    row("Linux · ARM 32-bit", "linux", "arm", "arm_hf")
    row("Linux · RISC-V and LoongArch", "linux", "riscv64", "loong64")
    row("Linux · MIPS", "linux", "mips_hf", "mipsle_hf", "mips64", "mips64le")
    required(seen == set(PLATFORMS), "Update the download table for the release matrix")
    extra = f"[SHA-256 checksums]({base}rfrp_sha256_checksums.txt)"
    if "-" not in v:
        extra += f" · [Offline source bundle]({base}rfrp_{v}_obs.tar.gz)"
    return "\n".join(["## Downloads", "", "| Platform | Packages |", "| --- | --- |", *rows, "", extra])


def image_notes(owner, v):
    commands = "\n".join(f"docker pull {owner}/{role}:{v}" for role in ("rfrps", "rfrpc"))
    return (f"## Container images\n\n[Docker Hub gateway](https://hub.docker.com/r/{owner}/rfrps) · "
            f"[Docker Hub client](https://hub.docker.com/r/{owner}/rfrpc)\n\n"
            f"```sh\n{commands}\n```\n\n"
            f"GitHub Container Registry also provides `ghcr.io/{owner}/rfrps:{v}` and "
            f"`ghcr.io/{owner}/rfrpc:{v}`.")


def highlights(v):
    if v == "0.3.1":
        return """## What's new · 主要改进

- **Native QUIC** improves single-client uploads with automatic worker selection. In [paired Docker tests](https://github.com/HuChengSheng/rfrp/pull/9), single-stream uploads rose from 347 to 725 MiB/s with compression off. Two simultaneous sessions saw 3.5% lower aggregate download throughput.
- **VNET** separates UDP from other traffic on direct links when both clients support it. Upgrade both clients to use the faster path.
- **Multi-IP gateways** now send UDP replies from the address that received the request where packet information is available.
- **Traffic totals** in the gateway CLI, dashboard and Prometheus include open connections. If your scripts add live bytes to these totals, remove that step to avoid double counting.

原生 QUIC 优化了自动线程模式下的单客户端上传。[Docker 配对测试](https://github.com/HuChengSheng/rfrp/pull/9)中，关闭压缩时单流上传从 347 提升到 725 MiB/s，双会话并发下载总吞吐下降 3.5%。VNET 直连会将 UDP 与其他流量分开转发，请升级两端客户端以启用该优化。多 IP 网关在系统支持获取数据包目的地址时，使用收到请求的 IP 回复 UDP。网关 CLI、仪表盘和 Prometheus 的累计流量已包含活动连接，请移除脚本中重复累加实时流量的步骤。

**Upgrade** · [English](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/docs/usage.md#upgrade-and-rollback) · [中文](https://github.com/HuChengSheng/rfrp/blob/v0.3.1/docs/usage_zh.md#升级与回退)

"""
    if v != "0.3.0":
        return ""
    return """## What's new · 主要改进

- **HTTP** reuses idle upstream connections across visitors while checking the route on every request.
- **TCP** lets each service choose multiplexed or dedicated connections. The client adjusts spare connections to demand. Eligible work connections reuse the authenticated session and can resume TLS 1.3.
- **Operations** now distinguish visitor and backend resets from tunnel failures. Automatic worker sizing, faster QUIC downloads and SSH channel cleanup round out this release.

HTTP 可在不同访问连接间复用空闲上游连接，仍逐次匹配路由。TCP 可按服务选择复用或独立连接，客户端按需调整预热数量。符合条件的工作连接复用会话授权并支持 TLS 1.3 会话恢复。新增连接重置统计，优化了自动线程配置和 QUIC 下载，修复了 SSH 通道关闭后资源未释放的问题。

"""


def upgrade_note(previous, v):
    if v.split("-")[0] == "0.3.0":
        return (
            "## Native mode upgrade · 原生模式升级\n\n"
            "**Upgrade the gateway, clients, visitors and embedded endpoints together.** "
            "v0.3.0 changes native work connection authorization and stream termination. "
            "Native peers on v0.2.0 or v0.1.1 cannot be mixed with this release. "
            "Back up configuration, credentials and Store data, then drain traffic before switching. "
            "For rollback, restore the previous binaries and their matching configuration on both ends. "
            "The frp protocol baseline remains v0.72.0.\n\n"
            "**请同时升级网关、客户端、访问端和嵌入式端点。** "
            "v0.3.0 更新了原生工作连接授权和流结束处理，不能与 v0.2.0 或 v0.1.1 原生端点混用。"
            "请先备份配置、凭据和 Store 数据，排空业务后再切换。回退时请同时恢复两端旧程序及配套配置。"
            "frp 兼容基准仍为 v0.72.0。\n\n"
        )
    if previous != (0, 1, 1) or tuple(map(int, v.split("-")[0].split("."))) <= previous:
        return ""
    return (
        "## Upgrading from v0.1.1 · 从 v0.1.1 升级\n\n"
        "You can keep using v0.1.1 in frp compatibility mode (`--mode frp`). "
        "**Native mode has changed substantially and is incompatible with v0.1.1.** "
        "Upgrade `rfrps` and all native `rfrpc` clients together. "
        "Remove `transport.compression` from the gateway. Native clients now default to automatic "
        "compression. Set `compression = \"off\"` on services that should stay uncompressed.\n\n"
        "For OIDC in frp mode, remove `auth.oidc.insecureSkipVerify = true`. "
        "Set `auth.oidc.trustedCaFile` for private identity provider CAs.\n\n"
        "The standalone Linux backup utility has been retired. Before upgrading, restore any "
        "encrypted archives with the original tool and key into a new directory. "
        "Back up configuration directories, external credentials and persistent volumes.\n\n"
        "v0.1.1 可继续使用 frp 兼容模式（`--mode frp`）。"
        "**原生模式有较大升级，与 v0.1.1 不兼容。** 请同时升级 `rfrps` 和所有原生 `rfrpc` 客户端。"
        "请移除网关的 `transport.compression`。原生客户端默认自动压缩，"
        "需要保持不压缩的服务请显式设置 `compression = \"off\"`。\n\n"
        "兼容模式使用 OIDC 时，请移除 `auth.oidc.insecureSkipVerify = true`。"
        "身份服务使用私有 CA 时请配置 `auth.oidc.trustedCaFile`。\n\n"
        "Linux 独立备份工具已移除。有旧加密归档时，请在升级前用原工具和备份密钥恢复到新目录。"
        "请备份配置目录、外部凭据和持久卷。\n\n"
    )


def gh_json(*args):
    return json.loads(subprocess.check_output(["gh", *args], text=True))


def main():
    v = version()
    tag = f"v{v}"
    repo, sha = os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_SHA"]
    if os.environ.get("RESUME_TAG"):
        from resume import source_commit
        sha = source_commit()
    else:
        required(os.environ.get("GITHUB_EVENT_NAME") == "push" and
                 os.environ.get("GITHUB_REF") == f"refs/tags/{tag}", "Only a tag push can publish")
    commit = gh_json("api", f"repos/{repo}/commits/{tag}")["sha"]
    required(commit == sha, "The tag moved since this workflow started")
    meta = matrix()
    stable = meta["stable"] == "true"
    images = [f"ghcr.io/{meta['owner']}/{role}" for role in ("rfrpc", "rfrps")]
    assets = sorted(str(f) for f in OUT.iterdir() if f.is_file())
    releases = gh_json("release", "list", "--limit", "100", "--json", "tagName,isDraft,isPrerelease")
    existing = next((r for r in releases if r["tagName"] == tag), None)
    previous = max((
        tuple(map(int, r["tagName"][1:].split(".")))
        for r in releases if not r["isDraft"] and not r["isPrerelease"]
        and re.fullmatch(r"v\d+\.\d+\.\d+", r["tagName"])), default=())
    latest = stable and previous <= tuple(map(int, v.split(".")))
    if existing is None:
        notes = highlights(v) + upgrade_note(previous, v) + downloads(repo, v) + "\n\n" + image_notes(meta["owner"], v)
        notes += f"\n\n[Installation guide](https://github.com/{repo}/blob/{tag}/docs/usage.md#installation)"
        run("gh", "release", "create", tag, "--draft", "--verify-tag", "--title", f"rfrp {tag}",
            "--generate-notes", "--notes", notes, *([] if stable else ["--prerelease"]))
    else:
        required(existing["isDraft"], "Refusing to replace a published release")
    run("gh", "release", "upload", tag, "--clobber", *assets)
    for image in images:
        role = image.rsplit("/", 1)[1]
        run("docker", "buildx", "build", "--target", role, "--platform", meta["platforms"],
            "--label", f"org.opencontainers.image.source=https://github.com/{repo}",
            "--label", f"org.opencontainers.image.revision={sha}",
            "--label", f"org.opencontainers.image.version={v}",
            "--label", "org.opencontainers.image.licenses=MIT",
            "-f", "packaging/Dockerfile", "-t", f"{image}:{v}", "--push", OUT / "images")
    run("gh", "release", "edit", tag, "--draft=false", f"--latest={str(latest).lower()}")
    if latest:
        for image in images:
            run("docker", "buildx", "imagetools", "create", "-t", f"{image}:latest", f"{image}:{v}")


if __name__ == "__main__":
    main()

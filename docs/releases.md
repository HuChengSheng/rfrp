# Releases and distribution

[简体中文](releases_zh.md) · [Release workflow](../.github/workflows/release.yml) · [GitHub Releases](https://github.com/HuChengSheng/rfrp/releases)

## Choose an archive

Download an archive for your OS and CPU from a published release and compare its SHA-256 digest with the entry in `rfrp_sha256_checksums.txt`. Each archive contains the client, gateway, documentation and license notices. Linux also includes `rfrp-backup`. Use the [quick start](../README.md#quick-start) to generate your own credentials.

| OS | Archive suffixes | Format |
|---|---|---|
| Linux | `amd64`, `arm64`, `arm`, `arm_hf`, `riscv64`, `loong64`, `mips_hf`, `mipsle_hf`, `mips64`, `mips64le` | tar.gz |
| Windows | `amd64`, `arm64` | zip |
| macOS (darwin) | `amd64`, `arm64` | tar.gz |
| FreeBSD and OpenBSD | `amd64` | tar.gz |
| Android | `arm64` (API 28, command-line binaries) | tar.gz |

The [matrix](../packaging/release.py) follows the OS and CPU combinations of [frp v0.72.1](https://github.com/fatedier/frp/releases/tag/v0.72.1). Check the actual assets for each release. Linux binaries use GNU libc and libgcc. Most use a Debian 12 build environment, with Debian 13 for LoongArch. Systems with older glibc or musl may need a local build. ARM uses ARMv5TE soft float or ARMv7 hard float. The 32-bit MIPS archives require hard float, unlike frp's soft-float builds. MIPS64 uses N64. The MIPS builds use a pinned nightly with rust-src. A build-local override corrects duplicate MIPS32 platform selectors in libc 0.2.191 for MIPS64 only. Review this override before upgrading libc.

## Linux packages on GitHub

Stable releases include four x86_64 packages in the SHA-256 manifest. The Debian 12 builder produces `rfrpc` and `rfrps` DEBs. The Rocky Linux 9 builder produces the two EL9 RPMs. Each package includes `rfrp-backup`. You can install either role or both on the same host. Verify the downloaded files first.

For example, to install the client after downloading version 0.1.0, use the command for your system. Substitute the version you downloaded. For the gateway, replace `rfrpc` with `rfrps`.

```sh
# Debian 12
sudo apt install ./rfrpc_0.1.0-1_amd64.deb

# Rocky Linux 9
sudo dnf install ./rfrpc-0.1.0-1.el9.x86_64.rpm
```

## Signed Linux repositories

The [package site](https://huchengsheng.github.io/rfrp/) serves the latest stable release. Until the first stable release, the signed indexes are empty. Install curl, GnuPG and CA certificates first. Download the public key and compare its **full fingerprint** with `D6CD 8E87 06D0 6A86 A64C 725B D13C C525 645B 23AD`. Stop if they differ.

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

For the gateway, replace `rfrpc` with `rfrps`. DNF may ask to trust the key separately for packages and metadata. Check both prompts. APT authenticates the signed index and package hashes. DNF verifies the metadata and each RPM. The signed RPMs have different hashes from the original GitHub downloads.

### Maintaining the repositories

After a stable release, [Linux repositories](../.github/workflows/repository.yml) verifies the four GitHub downloads, signs a fresh snapshot and deploys it to GitHub Pages. Rerun on `main` with **bootstrap** off to rebuild from the highest stable version. Initializing empty indexes is allowed only before the first stable release.

Use GitHub Actions as the Pages source. Keep the armored private key in the `package-signing` environment secret `REPOSITORY_SIGNING_KEY`. Limit deployment to `main` and release tags. Replace the [public key](../packaging/rfrp.asc) and both documented fingerprints before the key expires on 2029-12-16. Clients need the new key to verify the next signed snapshot.

## Images

After publication, pull `ghcr.io/huchengsheng/rfrpc:<version>` and `ghcr.io/huchengsheng/rfrps:<version>`. Omit the leading `v` in the image version. Each image uses the corresponding release binaries for Linux AMD64, ARM64, ARMv7 and RISC-V 64. The runtime uses UID 65532 and the working directory `/etc/rfrp`. Use [separate persistent volumes](usage.md#docker). Pin the version or image digest for deployments.

Both images include `rfrp-backup` alongside the main program. To check the backup commands in an existing container, run `docker exec rfrps rfrp-backup --help` or `docker exec rfrpc rfrp-backup --help`. For an offline backup, stop the service first and run a separate container with the same configuration volume and `--entrypoint rfrp-backup`.

## Prepare a release

1. Update the versions in `client/Cargo.toml`, `server/Cargo.toml` and `backup/Cargo.toml` together. Commit the updated lockfile and, for UI changes, the embedded assets generated by `make web`.
2. Select **Actions → Release → Run workflow** on the intended commit's branch. This builds the archives and checksums, assembles the multi-platform images and checks the AMD64 entrypoints. This manual run does not publish. Check all matrix jobs before tagging.
3. Push an annotated tag matching the three versions, such as `v0.1.0`. Restrict who can push release tags. A tag push triggers a fresh build. The workflow requires all 17 archives, checks their contents and prepares a draft release. It pushes both versioned images before making the release public. An existing public release is protected. A failed publication can leave a draft or one versioned image. Inspect them and rerun the failed job for the same tag.
4. Stable releases include the four Linux packages and the offline source bundle. The newest stable version also updates both `latest` tags. Prereleases such as `v0.2.0-rc.1` receive versioned image tags and a GitHub prerelease. They skip the DEBs, RPMs, signed repositories, crates.io and `latest`.
5. GitHub must allow Actions to write repository contents and packages. The publish job uses the repository's built-in token. After the first push, check the visibility of each [GitHub Container Registry package](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry) before advertising anonymous pulls.

## Rust SDK publication

Application developers use [rfrp-client](../sdk/rust/client/README.md) or [rfrp-server](../sdk/rust/server/README.md). The [packaging script](../packaging/sdk.py) stages both SDKs and 13 implementation crates in a temporary workspace. The original manifests keep `publish = false` to guard against publishing the CLI and local path dependencies. The staged manifests use exact versions for internal dependencies, with project-specific names for the bundled template libraries. Cargo publishes all 15 crates publicly. Consumers need only the SDK for their role.

1. Before tagging, align the non-vendored package versions listed in the script with the release version and update Cargo.lock. Run **Actions → Rust SDK → Run workflow** with **publish** unchecked. The workflow compiles the examples and documentation, performs a Cargo dry run and saves the checked archives as `sdk-crates`. Review the contents and names before the first upload.
2. To enable uploads, configure the GitHub environment `crates-io` for protected release tags. Store a [crates.io API token](https://crates.io/settings/tokens) as the environment secret `CARGO_REGISTRY_TOKEN`. The first upload needs permission to create the listed crates. Use a restricted token for subsequent updates. Set the Actions repository variable `SDK_PUBLISH_ENABLED` to `true` only when ready.
3. A stable release triggers the [SDK workflow](../.github/workflows/sdk.yml) after GitHub publication. For a manual upload, select the matching stable tag and check **publish**. The workflow checks the public release and commit. Leave the switch off for validation only. A failed registry upload does not remove published GitHub assets.
4. If an upload stops partway through, check the registry before retrying. Wait for indexing or any rate limit to clear. A retry skips identical published archives and stops if their checksums differ. Never replace an existing version. For changed content, prepare a new version.

## Optional Open Build Service distribution

The [OBS workflow](../.github/workflows/obs.yml) is disabled by default. Release builds still produce `rfrp_<version>_obs.tar.gz` for stable versions. It contains an RPM spec, a Debian .dsc, a Debian packaging tarball and a shared source tarball with locked Cargo dependencies and the embedded console. The recipes build two packages per format, `rfrpc` and `rfrps`, offline. Installing either package provides `rfrp-backup` without starting a service or creating credentials.

Each package owns its own copy of the backup utility. When both are installed, the system alternatives mechanism selects the gateway copy by default. Upgrades work in place. Removing one package leaves the other copy available.

1. Create a dedicated project and an empty package named `rfrp` on [OBS](https://build.opensuse.org/). Select Debian, Ubuntu or RPM repositories with Rust 1.95 or later and matching Cargo. Start with x86_64 and add aarch64 where build workers and dependencies are available. Enable signing and publishing on the intended repositories only.
2. In **Settings → Secrets and variables → Actions**, add a variable `OBS_PROJECT` with the exact project name, for example `home:alice:rfrp`. Add secrets `OBS_USER` and `OBS_PASSWORD` for a dedicated account with package write access. Set the variable `OBS_ENABLED` to `true` last.
3. To submit an existing published stable tag, run **Open Build Service** manually on `main`. The job refuses prereleases, downgrades and unrelated package files. Set `OBS_ENABLED` to `false` to stop further submissions.
4. Check build results, repository metadata and signing fingerprints on OBS before sharing installation commands. A successful source submission only confirms that OBS accepted the files. Package availability depends on the selected repositories.

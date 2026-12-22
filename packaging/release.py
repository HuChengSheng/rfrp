"""Build and verify rfrp release archives. Run from the repository root with Python 3."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import zipfile


# The names on the left are release asset suffixes. Explicit ABI labels matter on MIPS.
# Linux cross targets use Debian GCC, the matching glibc sysroot and QEMU user mode.
LINUX = {
    "linux_amd64": ("x86_64-unknown-linux-gnu", "", ""),
    "linux_arm64": ("aarch64-unknown-linux-gnu", "aarch64-linux-gnu", "aarch64"),
    "linux_arm": ("armv5te-unknown-linux-gnueabi", "arm-linux-gnueabi", "arm"),
    "linux_arm_hf": ("armv7-unknown-linux-gnueabihf", "arm-linux-gnueabihf", "arm"),
    "linux_riscv64": ("riscv64gc-unknown-linux-gnu", "riscv64-linux-gnu", "riscv64"),
    "linux_loong64": ("loongarch64-unknown-linux-gnu", "loongarch64-linux-gnu", "loongarch64"),
    "linux_mips_hf": ("mips-unknown-linux-gnu", "mips-linux-gnu", "mips"),
    "linux_mipsle_hf": ("mipsel-unknown-linux-gnu", "mipsel-linux-gnu", "mipsel"),
    "linux_mips64": ("mips64-unknown-linux-gnuabi64", "mips64-linux-gnuabi64", "mips64"),
    "linux_mips64le": ("mips64el-unknown-linux-gnuabi64", "mips64el-linux-gnuabi64", "mips64el"),
}
NATIVE = {
    "darwin_amd64": ("macos-15-intel", "x86_64-apple-darwin"),
    "darwin_arm64": ("macos-26", "aarch64-apple-darwin"),
    "windows_amd64": ("windows-2025", "x86_64-pc-windows-msvc"),
    "windows_arm64": ("windows-11-arm", "aarch64-pc-windows-msvc"),
    "freebsd_amd64": ("ubuntu-24.04", "x86_64-unknown-freebsd"),
    "freebsd_arm64": ("ubuntu-24.04", "aarch64-unknown-freebsd"),
    "openbsd_amd64": ("ubuntu-24.04", "x86_64-unknown-openbsd"),
    "openbsd_arm64": ("ubuntu-24.04", "aarch64-unknown-openbsd"),
    "android_arm64": ("ubuntu-24.04", "aarch64-linux-android"),
}
PLATFORMS = [*LINUX, *NATIVE]
BSD_ARM64 = ("freebsd_arm64", "openbsd_arm64")
IMAGES = {"amd64": "linux_amd64", "arm64": "linux_arm64", "arm/v7": "linux_arm_hf",
          "riscv64": "linux_riscv64"}
RUST = "1.97.1"
NIGHTLY = "nightly-2026-07-15"
OUT = Path(os.environ.get("RFRP_DIST", "dist"))
LICENSES = {
    "LICENSE": "LICENSE",
    "vendor/gtmpl-ng/LICENSE": "licenses/gtmpl-ng.LICENSE",
    "vendor/russh/LICENSE": "licenses/russh.LICENSE",
    "vendor/gtmpl_value_ng/LICENSE": "licenses/gtmpl_value_ng.LICENSE",
    "server/src/dashboard/assets/vue-license.txt": "licenses/vue.LICENSE",
}
GUIDES = ("README.md", "README_zh.md", "SECURITY.md", "SECURITY_zh.md")
PROJECT = "HuChengSheng/rfrp"


def run(*cmd, **kwargs):
    subprocess.run(list(map(str, cmd)), check=True, **kwargs)


def required(condition, message):
    if not condition:
        raise SystemExit(message)


def guide(path, v):
    """Pin project links to this release and reject relative links in packaged guides."""
    text = Path(path).read_text(encoding="utf-8")
    for site in (f"github.com/{PROJECT}/blob", f"github.com/{PROJECT}/tree",
                 f"raw.githubusercontent.com/{PROJECT}"):
        text = text.replace(f"https://{site}/main/", f"https://{site}/v{v}/")
    for url in re.findall(r'(?:\]\(\s*|(?:src|href)=["\']|^\[[^\]]+\]:\s*)([^\s)"\']+)', text, re.M):
        required(url.startswith(("https://", "http://", "mailto:")), f"Relative link in {path}: {url}")
    return text.encode("utf-8")


def version():
    values = []
    for crate in ("client", "server"):
        text = Path(crate, "Cargo.toml").read_text(encoding="utf-8")
        match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', text)
        required(match, f"No version in {crate}")
        values.append(match[1])
    v = values[0]
    required(len(set(values)) == 1, f"Inconsistent release versions {values}")
    number = r"(?:0|[1-9]\d*)"
    required(re.fullmatch(rf"{number}\.{number}\.{number}(?:-(?:alpha|beta|rc)\.{number})?", v, re.ASCII),
             "Expected X.Y.Z or X.Y.Z-rc.N, -beta.N or -alpha.N")
    if os.environ.get("GITHUB_REF_TYPE") == "tag":
        required(os.environ["GITHUB_REF_NAME"] == "v" + v, "Tag must match the client and server versions")
    return v


def resume_platforms():
    group = os.environ.get("RESUME_BUILD") or "bsd_arm64"
    required(group in ("bsd_arm64", "darwin_arm64"), "Unexpected recovery platform")
    return BSD_ARM64 if group == "bsd_arm64" else ("darwin_arm64",)


def matrix(bsd_arm64=False, resume=False):
    v = version()
    jobs = []
    platforms = BSD_ARM64 if bsd_arm64 else PLATFORMS
    if resume:
        platforms = resume_platforms()
    for name in platforms:
        job = {"name": name, "runner": "ubuntu-24.04",
               "kind": name.split("_")[0], "image": f"rust:{RUST}-bookworm"}
        if name in NATIVE:
            job["runner"] = NATIVE[name][0]
        if resume and name == "darwin_arm64":
            job["runner"] = NATIVE["darwin_amd64"][0]
        if job["kind"] in ("freebsd", "openbsd"):
            job["arch"] = NATIVE[name][1].split("-")[0]
        if name == "linux_loong64":
            job["image"] = f"rust:{RUST}-trixie"
        jobs.append(job)
    return {"matrix": json.dumps({"include": jobs}, separators=(",", ":")),
            "version": v, "rust": RUST, "stable": str("-" not in v).lower(),
            "owner": os.environ.get("GITHUB_REPOSITORY_OWNER", "local").lower(),
            "platforms": ",".join("linux/" + k for k in IMAGES)}


def linux_setup(name):
    target, gcc, _ = LINUX[name]
    if gcc:
        sources = Path("/etc/apt/sources.list.d/debian.sources")
        if sources.is_file():
            sources.write_text(sources.read_text().replace("http://deb.debian.org/", "https://deb.debian.org/"))
        run("apt-get", "update")
        run("apt-get", "install", "-y", "--no-install-recommends", "g++-" + gcc,
            "cmake", "clang", "libclang-dev", "bindgen", "qemu-user")
        if target.startswith("mips"):
            run("rustup", "toolchain", "install", NIGHTLY, "--profile", "minimal",
                "--component", "rust-src", "--no-self-update")
        else:
            run("rustup", "target", "add", target)


def cross_env(target, cc, cxx, ar):
    key = target.replace("-", "_")
    os.environ.update({"CC_" + key: str(cc), "CXX_" + key: str(cxx), "AR_" + key: str(ar),
                       "CARGO_TARGET_" + key.upper() + "_LINKER": str(cc)})


def binaries(name):
    if name.startswith("windows"):
        return ["rfrpc.exe", "rfrps.exe"]
    return ["rfrpc", "rfrps"]


def build(name, temp):
    target = LINUX[name][0] if name in LINUX else NATIVE[name][1]
    args = ["cargo"]
    flags = []
    emulator = []
    host = subprocess.check_output(["rustc", "-vV"], text=True).split("host: ")[1].splitlines()[0]
    mac_cross = name == "darwin_arm64" and host == "x86_64-apple-darwin"
    if name in LINUX and LINUX[name][1]:
        _, gcc, qemu = LINUX[name]
        cross_env(target, gcc + "-gcc", gcc + "-g++", gcc + "-ar")
        emulator = ["qemu-" + qemu, "-L", "/usr/" + gcc]
        if name == "linux_arm":
            emulator += ["-cpu", "arm926"]
        if target.startswith("mips"):
            args += ["+" + NIGHTLY]
            flags += ["-Zbuild-std"]
            if target.startswith("mips64"):
                from mips64 import patched_libc
                args += patched_libc(temp)
    elif name in BSD_ARM64 and host == "x86_64-unknown-linux-gnu":
        import bsd_arm64
        cross_env(target, *bsd_arm64.configure(target, Path(temp), NIGHTLY))
        args += ["+" + NIGHTLY]
        flags += ["-Zbuild-std"]
    elif mac_cross:
        os.environ["SDKROOT"] = subprocess.check_output(["xcrun", "--sdk", "macosx", "--show-sdk-path"], text=True).strip()
    elif name == "android_arm64":
        ndk = Path(os.environ["ANDROID_NDK_HOME"])
        prefix = ndk / "toolchains/llvm/prebuilt/linux-x86_64/bin"
        cross_env(target, prefix / "aarch64-linux-android28-clang",
                  prefix / "aarch64-linux-android28-clang++", prefix / "llvm-ar")
        os.environ["ANDROID_NDK_ROOT"] = str(ndk)
    else:
        required(host == target, f"{name} needs {target}, got {host}")
    root = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    if target != host:
        flags += ["--target", target]
        root = root / target
    for binary in binaries(name):
        flags += ["--bin", binary.removesuffix(".exe")]
    run(*args, "build", "--locked", "--release", *flags)
    path = root / "release"
    for binary in binaries(name):
        exe = path / binary
        if mac_cross:
            arch = subprocess.check_output(["lipo", "-archs", exe], text=True).strip()
            required(arch == "arm64", f"Unexpected Mach-O architecture: {arch}")
            run("codesign", "--verify", "--strict", exe)
        elif name == "android_arm64" or (name in BSD_ARM64 and target != host):
            with exe.open("rb") as f:
                header = f.read(20)
            required(header[:6] == b"\x7fELF\x02\x01" and header[18:] == b"\xb7\x00", "Expected ARM64 ELF")
        else:
            out = subprocess.check_output([*emulator, str(exe), "--version"], text=True)
            required(version() in out.split(), f"Unexpected {binary} version {out}")
    return path


def basename(name):
    return f"rfrp_{version()}_{name}"


def archive_name(name):
    return basename(name) + (".zip" if name.startswith("windows") else ".tar.gz")


def package(name):
    OUT.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        binary_dir = build(name, tmp)
        stage = Path(tmp) / basename(name)
        stage.mkdir()
        for binary in binaries(name):
            shutil.copyfile(binary_dir / binary, stage / binary)
            (stage / binary).chmod(0o755)
        for src, dst in LICENSES.items():
            (stage / dst).parent.mkdir(exist_ok=True)
            shutil.copyfile(src, stage / dst)
        for doc in GUIDES:
            (stage / doc).write_bytes(guide(doc, version()))
        path = OUT / archive_name(name)
        if name.startswith("windows"):
            with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
                for f in sorted(stage.rglob("*")):
                    if f.is_file():
                        z.write(f, f.relative_to(tmp).as_posix())
        else:
            with tarfile.open(path, "w:gz") as tar:
                tar.add(stage, arcname=stage.name)
    print(path)


def linux_packages(v, fmt):
    suffix = f"_{v}-1_amd64.deb" if fmt == "deb" else f"-{v}-1.el9.x86_64.rpm"
    return {role: role + suffix for role in ("rfrpc", "rfrps")}


def verify_bsd_archive(tar, name):
    machine = 183 if name.endswith("_arm64") else 62
    for binary in binaries(name):
        entry = tar.getmember(f"{basename(name)}/{binary}")
        with tar.extractfile(entry) as f:
            header = f.read(20)
        required(entry.mode & 0o111 and header[:6] == b"\x7fELF\x02\x01" and
                 int.from_bytes(header[18:20], "little") == machine,
                 f"Wrong ELF architecture or mode for {name}/{binary}")


def verify_contents(name, members, read):
    prefix = basename(name) + "/"
    expected = {prefix + f for f in (*binaries(name), *LICENSES.values(), *GUIDES)}
    required(set(members) == expected and len(members) == len(expected),
             f"Unexpected or missing archive entries for {name}: {set(members) ^ expected}")
    for doc in GUIDES:
        required(read(prefix + doc) == guide(doc, version()), f"Incorrect {doc} in {name}")


def verify(bsd_arm64=False):
    platforms = BSD_ARM64 if bsd_arm64 else PLATFORMS
    expected = {archive_name(name) for name in platforms}
    if not bsd_arm64 and "-" not in version():
        expected.add(f"rfrp_{version()}_obs.tar.gz")
        for fmt in ("deb", "rpm"):
            expected.update(linux_packages(version(), fmt).values())
    found = {p.name for p in OUT.iterdir()}
    required(found == expected, f"Unexpected or missing assets {found ^ expected}")
    for name in platforms:
        path = OUT / archive_name(name)
        files = [basename(name) + "/" + f for f in [*binaries(name), *LICENSES.values()]]
        if path.suffix == ".zip":
            with zipfile.ZipFile(path) as z:
                verify_contents(name, z.namelist(), z.read)
                required(z.testzip() is None and all(z.getinfo(f).file_size for f in files), path)
        else:
            with tarfile.open(path) as t:
                dirs = {basename(name), basename(name) + "/licenses"}
                verify_contents(name, [e.name for e in t if not (e.isdir() and e.name in dirs)],
                                lambda f: t.extractfile(f).read())
                required(all(t.getmember(f).isfile() and t.getmember(f).size for f in files), path)
                if name.startswith(("freebsd_", "openbsd_")):
                    verify_bsd_archive(t, name)
    sums = []
    for asset in sorted(expected):
        with (OUT / asset).open("rb") as f:
            if asset.endswith(".deb"):
                required(f.read(8) == b"!<arch>\n", f"Invalid DEB file {asset}")
            if asset.endswith(".rpm"):
                required(f.read(4) == b"\xed\xab\xee\xdb", f"Invalid RPM file {asset}")
            f.seek(0)
            digest = hashlib.file_digest(f, "sha256").hexdigest()
        sums.append(f"{digest}  {asset}\n")
    (OUT / "rfrp_sha256_checksums.txt").write_text("".join(sums), encoding="ascii")


def image_context():
    base = OUT / "images"
    (base / "config").mkdir(parents=True, exist_ok=True)
    shutil.copyfile("/etc/ssl/certs/ca-certificates.crt", base / "ca-certificates.crt")
    for platform, name in IMAGES.items():
        folder = base / platform.split("/")[0]
        folder.mkdir(parents=True, exist_ok=True)
        with tarfile.open(OUT / archive_name(name)) as t:
            for binary in binaries(name):
                entry = t.getmember(basename(name) + "/" + binary)
                required(entry.isfile(), f"Invalid {binary}")
                with t.extractfile(entry) as src, (folder / binary).open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                (folder / binary).chmod(0o755)
    for src, dst in LICENSES.items():
        dst = OUT / "images" / "licenses" / Path(dst).name
        dst.parent.mkdir(exist_ok=True)
        shutil.copyfile(src, dst)


if __name__ == "__main__":
    cli = argparse.ArgumentParser()
    cli.add_argument("command", choices=["plan", "verify", "images", "build"])
    cli.add_argument("name", nargs="?", choices=PLATFORMS)
    cli.add_argument("--setup", action="store_true")
    cli.add_argument("--bsd-arm64", action="store_true", help="Check only the two BSD ARM64 archives")
    args = cli.parse_args()
    if args.bsd_arm64:
        required(args.command in ("plan", "verify") and os.environ.get("GITHUB_EVENT_NAME") != "push",
                 "BSD-only checks cannot be used for a release push")
    if args.command == "plan":
        for key, val in matrix(args.bsd_arm64, resume=bool(os.environ.get("RESUME_TAG"))).items():
            print(f"{key}={val}")
    elif args.command == "verify":
        verify(args.bsd_arm64)
    elif args.command == "images":
        image_context()
    else:
        required(args.name, "A build needs a platform name")
        version()
        if args.setup and args.name in BSD_ARM64:
            import bsd_arm64
            bsd_arm64.setup(NIGHTLY)
        elif args.setup:
            linux_setup(args.name)
        package(args.name)

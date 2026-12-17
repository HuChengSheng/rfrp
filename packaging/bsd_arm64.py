#!/usr/bin/env python3
"""Build AArch64 BSD binaries on Linux using the release system headers and libraries."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys


SETS = {
    "freebsd": ("https://download.freebsd.org/releases/arm64/aarch64/15.1-RELEASE/", {
        "base.txz": ("5b7a46a0abfbe23a1d4454b5600e2efcfce16b705bc7e9c851c37470c035ef98",
                     ["./usr/include", "./usr/lib", "./lib", "./libexec"]),
    }),
    "openbsd": ("https://cdn.openbsd.org/pub/OpenBSD/8.0/arm64/", {
        "base80.tgz": ("92cfeda3da21d14f10f0687d194a3a6ec99fbf89140f927369e37f917ca35ed9",
                       ["./usr/lib", "./usr/libexec/ld.so"]),
        "comp80.tgz": ("7552eaf6ee6c607a3fb174e0a77efcd40aa6c62540884069cf2dffc7b8c0c10d",
                       ["./usr/include", "./usr/lib"]),
    }),
}


def setup(nightly):
    sources = Path("/etc/apt/sources.list.d/debian.sources")
    sources.write_text(sources.read_text().replace("http://deb.debian.org/", "https://deb.debian.org/"))
    subprocess.run(["apt-get", "update"], check=True)
    subprocess.run(["apt-get", "install", "-y", "--no-install-recommends", "clang-19", "llvm-19",
                    "libclang-19-dev", "lld-19", "libarchive-tools", "cmake", "bindgen"], check=True)
    subprocess.run(["rustup", "toolchain", "install", nightly, "--profile", "minimal",
                    "--component", "rust-src,llvm-tools", "--no-self-update"], check=True)


def configure(target, root, nightly):
    system = target.split("-")[-1]
    url, sets = SETS[system]
    for name, (digest, paths) in sets.items():
        path = root / name
        subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location",
                        "--proto", "=https", "--retry", "2", "--connect-timeout", "20",
                        "--max-time", "900", "--output", path, url + name], check=True)
        with path.open("rb") as f:
            if hashlib.file_digest(f, "sha256").hexdigest() != digest:
                raise SystemExit(f"Unexpected system archive digest for {name}")
        subprocess.run(["bsdtar", "-xf", path, "-C", root, "--no-same-owner", *paths], check=True)
    key = target.replace("-", "_")
    if system == "openbsd":
        # OpenBSD ships versioned shared libraries. Linux LLD expects unversioned linker names.
        for so in (root / "usr/lib").glob("*.so.*.*"):
            link = so.with_name(so.name.split(".so.")[0] + ".so")
            if not link.exists():
                link.symlink_to(so.name)
        for flag in ("CFLAGS_", "CXXFLAGS_"):
            os.environ[flag + key] = "-fstack-protector-strong"
        rust = subprocess.check_output(["rustc", "+" + nightly, "--print", "sysroot"], text=True).strip()
        os.environ["BSD_LLC"] = str(Path(rust) / "lib/rustlib/x86_64-unknown-linux-gnu/bin/llc")
    os.environ["BINDGEN_EXTRA_CLANG_ARGS_" + key] = f"--sysroot={root} --target={target}"
    os.environ["BSD_TARGET"] = target
    for name in ("cc", "cxx"):
        wrapper = root / name
        shutil.copyfile(__file__, wrapper)
        wrapper.chmod(0o755)
    return root / "cc", root / "cxx", "llvm-ar-19"


def compiler():
    wrapper = Path(sys.argv[0]).resolve()
    target = os.environ["BSD_TARGET"]
    args = sys.argv[1:]
    clang = "clang-19" if wrapper.name == "cc" else "clang++-19"
    cmd = [clang, "--target=" + target, "--sysroot=" + str(wrapper.parent),
           "-fuse-ld=lld-19", "-Wno-unused-command-line-argument", *args]
    # Clang 19 crashes during OpenBSD ARM64 stack protector lowering. Use Rust's
    # LLVM 22 backend for C objects, keeping the stack protector enabled.
    if (target.endswith("-openbsd") and "-c" in args and "-o" in args and "-E" not in args
            and any(arg.endswith((".c", ".cc", ".cpp")) for arg in args)):
        output = args[args.index("-o") + 1]
        cmd[cmd.index("-o") + 1] = output + ".bc"
        subprocess.run([*cmd, "-emit-llvm"], check=True)
        cmd = [os.environ["BSD_LLC"], "-relocation-model=pic", "-filetype=obj",
               "-o", output, output + ".bc"]
    os.execvp(cmd[0], cmd)


if __name__ == "__main__":
    compiler()

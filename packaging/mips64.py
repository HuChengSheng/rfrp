"""Work around the duplicate MIPS32 cfg entries in libc 0.2.191 for GNU MIPS64."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess


def patched_libc(directory):
    # Use a temporary Cargo path override. Never modify the cache, lockfile or host.
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1"]))
    libc, = [Path(p["manifest_path"]).parent for p in metadata["packages"]
             if p["name"] == "libc" and p["version"] == "0.2.191"]
    dst = Path(directory) / "libc"
    shutil.copytree(libc, dst)
    module = dst / "src/new/glibc/sysdeps/unix/linux/mod.rs"
    if hashlib.sha256(module.read_bytes()).hexdigest() != "6767c3a69ca33759c9d13ff6dedfdcc33dca1f7c366f08577e54fc80f6d1038b":
        raise ValueError("Review MIPS64 cfg workaround after updating libc")
    # Use the crate's existing MIPS definitions for sigaction, signal numbers and socket types.
    pair = '            target_arch = "mips",\n            target_arch = "mips32r6",\n'
    text = module.read_text(encoding="utf-8")
    if text.count(pair * 2) != 3:
        raise ValueError("Unexpected libc cfg layout")
    wide = pair.replace('"mips"', '"mips64"').replace('"mips32r6"', '"mips64r6"')
    module.write_text(text.replace(pair * 2, pair + wide), encoding="utf-8")
    return ["--config", "paths=" + json.dumps([str(dst)])]

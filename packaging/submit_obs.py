"""Submit a verified stable GitHub source bundle to an existing dedicated OBS package."""
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

from release import OUT, required

API = "https://api.opensuse.org"
SOURCE = re.compile(r"rfrp_(\d+\.\d+\.\d+)(?:-1\.dsc|-1\.debian\.tar\.xz|\.orig\.tar\.xz)")


def unpack(folder):
    tag = os.environ["RELEASE_TAG"]
    required(re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag), "Expected a stable vX.Y.Z tag")
    v = tag[1:]
    bundle = OUT / f"rfrp_{v}_obs.tar.gz"
    sums = (OUT / "rfrp_sha256_checksums.txt").read_text(encoding="ascii").splitlines()
    with bundle.open("rb") as f:
        digest = hashlib.file_digest(f, "sha256").hexdigest()
    required(sums.count(f"{digest}  {bundle.name}") == 1, "Invalid source checksum")
    names = {"rfrp.spec", f"rfrp_{v}-1.dsc", f"rfrp_{v}.orig.tar.xz", f"rfrp_{v}-1.debian.tar.xz"}
    with tarfile.open(bundle) as tar:
        required(len(tar.getmembers()) == 4 and set(tar.getnames()) == names, "Unexpected OBS files")
        for entry in tar:
            required(entry.isfile() and 0 < entry.size < 500_000_000, "Invalid source")
            with tar.extractfile(entry) as src, (folder / entry.name).open("xb") as dst:
                shutil.copyfileobj(src, dst)
    return v


def submit(root, source, v):
    project = os.environ["OBS_PROJECT"]
    user, password = os.environ.pop("OBS_USER"), os.environ.pop("OBS_PASSWORD")
    required(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9:_.+-]*", project), "Invalid OBS project")
    required(user and password and "\n" not in user + password and "\r" not in user + password,
             "Missing or invalid OBS credentials")
    config = root / "oscrc"
    config.touch(mode=0o600)
    config.write_text(f"[general]\napiurl = {API}\n[{API}]\nuser = {user}\npass = {password}\n",
                      encoding="utf-8")
    checkout = root / "checkout"

    def osc(*args):
        subprocess.run(["osc", "--config", str(config), "-A", API, *args], check=True,
                       cwd=checkout if checkout.exists() else root, stdin=subprocess.DEVNULL, timeout=600)

    osc("checkout", "-o", str(checkout), project, "rfrp")
    required((checkout / ".osc").is_dir(), "Expected an OBS package checkout")
    for previous in checkout.iterdir():
        if previous.name == ".osc":
            continue
        match = SOURCE.fullmatch(previous.name)
        required(previous.is_file() and not previous.is_symlink() and (match or previous.name == "rfrp.spec"),
                 f"Unexpected file in OBS checkout: {previous.name}")
        if match:
            old = match[1]
            required(tuple(map(int, old.split("."))) <= tuple(map(int, v.split("."))),
                     "Cannot roll back the OBS repository")
            if old != v:
                previous.unlink()
    for f in source.iterdir():
        shutil.copyfile(f, checkout / f.name)
    osc("addremove")
    osc("commit", "-m", f"Release rfrp {v}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        source = root / "source"
        source.mkdir()
        version = unpack(source)
        if sys.argv[1:] == ["submit"]:
            submit(root, source, version)
        else:
            required(sys.argv[1:] == ["verify"], "Expected verify or submit")
            print("Verified OBS bundle", version)

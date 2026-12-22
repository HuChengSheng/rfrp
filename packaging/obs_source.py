"""Make a Debian quilt source package and an RPM spec sharing the same offline source."""
from datetime import datetime, timezone
from email.utils import format_datetime
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

from release import LICENSES, OUT, guide, required, run, version

ROOT = Path.cwd()
RULES = ROOT / "packaging/obs"


def bundle():
    v = version()
    required("-" not in v, "Linux distribution packages require a stable version")
    epoch = int(os.environ.get("SOURCE_DATE_EPOCH") or
                subprocess.check_output(["git", "log", "-1", "--format=%ct"], text=True))
    os.environ["SOURCE_DATE_EPOCH"] = str(epoch)
    date = format_datetime(datetime.fromtimestamp(epoch, timezone.utc))
    OUT.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        root = work / f"rfrp-{v}"
        root.mkdir()
        for path in ("client", "server", "libs", "sdk", "vendor", "web"):
            shutil.copytree(path, root / path, ignore=shutil.ignore_patterns(
                "docs", "target", "node_modules", "dist", ".git", ".env*", "*.log", "*.key", "*.pem"))
        for path in ("Cargo.toml", "Cargo.lock", "LICENSE"):
            shutil.copyfile(path, root / path)
        for folder in (Path("."), Path("sdk/rust/client"), Path("sdk/rust/server")):
            for doc in ("README.md", "README_zh.md"):
                (root / folder / doc).write_bytes(guide(folder / doc, v))
        for source, dest in LICENSES.items():
            if source != dest:
                (root / dest).parent.mkdir(exist_ok=True)
                shutil.copyfile(source, root / dest)
        run("cargo", "vendor", "--locked", "--versioned-dirs", "--quiet", "crates", cwd=root)
        (root / ".cargo").mkdir()
        (root / ".cargo/config.toml").write_text(
            '[source.crates-io]\nreplace-with = "offline"\n[source.offline]\ndirectory = "crates"\n',
            encoding="utf-8")
        # Verify with a clean Cargo home so the registry cache cannot hide missing sources.
        run("cargo", "metadata", "--frozen", "--format-version", "1", cwd=root,
            env=dict(os.environ, CARGO_HOME=str(work / "empty-cargo")), stdout=subprocess.DEVNULL)
        # dh_clean removes *.orig, including checksummed Cargo.toml.orig files.
        # Keep the registry intact until the build phase. Only the outer tar is compressed.
        run("tar", "--sort=name", f"--mtime=@{epoch}", "--owner=0", "--group=0",
            "--numeric-owner", "-cf", "crates.tar", "crates", cwd=root)
        (root / "crates").rename(work / "expanded-crates")
        orig = work / f"rfrp_{v}.orig.tar.xz"
        run("tar", "--sort=name", f"--mtime=@{epoch}", "--owner=0", "--group=0",
            "--numeric-owner", "-cJf", orig, root.name, cwd=work,
            env=dict(os.environ, XZ_OPT="-T2 -3"))
        deb = root / "debian"
        (deb / "source").mkdir(parents=True)
        (deb / "source/format").write_text("3.0 (quilt)\n", encoding="ascii")
        shutil.copyfile(RULES / "debian.control", deb / "control")
        shutil.copyfile(RULES / "debian.rules", deb / "rules")
        (deb / "rules").chmod(0o755)
        for role in ("rfrpc", "rfrps"):
            shutil.copyfile(RULES / "debian.postinst", deb / f"{role}.postinst")
        (deb / "copyright").write_text("\n\n".join(
            name + "\n" + Path(name).read_text(encoding="utf-8") for name in LICENSES), encoding="utf-8")
        (deb / "changelog").write_text(
            f"rfrp ({v}-1) unstable; urgency=medium\n\n  * Release {v}.\n\n"
            f" -- rfrp contributors <10671852+HuChengSheng@users.noreply.github.com>  {date}\n", encoding="utf-8")
        run("dpkg-source", "-Zxz", "-z3", "-b", root.name, cwd=work)
        spec = work / "rfrp.spec"
        spec.write_text((RULES / spec.name).read_text(encoding="utf-8").replace("@VERSION@", v), encoding="utf-8")
        dsc = work / f"rfrp_{v}-1.dsc"
        delta = work / f"rfrp_{v}-1.debian.tar.xz"
        # Use the .dsc and .spec directly as OBS build descriptions.
        with tarfile.open(OUT / f"rfrp_{v}_obs.tar.gz", "w:gz", compresslevel=1) as package:
            for src in (spec, dsc, orig, delta):
                package.add(src, arcname=src.name)


if __name__ == "__main__":
    bundle()

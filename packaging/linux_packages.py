"""Build the stable x86_64 GitHub assets from the same offline source used by OBS."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile

from release import OUT, RUST, linux_packages, required, run, version


def build(fmt):
    v = version()
    required("-" not in v, "Distribution packages require a stable version")
    required(os.uname().machine == "x86_64", "Expected an x86_64 package builder")
    required(subprocess.check_output(["rustc", "--version"], text=True).startswith(f"rustc {RUST} "),
             "Unexpected Rust toolchain")
    os.environ["CARGO_NET_OFFLINE"] = "true"
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        with tarfile.open(OUT / f"rfrp_{v}_obs.tar.gz", "r:gz") as source:
            for name in ("rfrp.spec", f"rfrp_{v}-1.dsc", f"rfrp_{v}.orig.tar.xz", f"rfrp_{v}-1.debian.tar.xz"):
                entry = source.getmember(name)
                required(entry.isfile(), f"Invalid input {name}")
                with source.extractfile(entry) as src, (work / name).open("xb") as dst:
                    shutil.copyfileobj(src, dst)
        # These isolated builders supply Rust outside the distribution's package database.
        # Check the actual compiler above. OBS uses the native BuildRequires instead.
        if fmt == "deb":
            run("dpkg-source", "-x", f"rfrp_{v}-1.dsc", cwd=work)
            run("dpkg-buildpackage", "-b", "-d", "-us", "-uc", cwd=work / f"rfrp-{v}")
            output = work
        else:
            run("rpmbuild", "-bb", "--nodeps", "--define", f"_topdir {work}/build",
                "--define", f"_sourcedir {work}", work / "rfrp.spec", cwd=work)
            output = work / "build/RPMS/x86_64"
        for role, filename in linux_packages(v, fmt).items():
            package = output / filename
            cmd = ["dpkg-deb", "-c"] if fmt == "deb" else ["rpm", "-qpl"]
            listing = subprocess.check_output([*cmd, package], text=True)
            files = [line.split()[-1].removeprefix(".") for line in listing.splitlines()]
            required(all("docs" not in Path(path).parts for path in files), f"Unexpected docs in {filename}")
            programs = [path for path in files if path.startswith("/usr/bin/") and not path.endswith("/")]
            required(programs == [f"/usr/bin/{role}"] and not any(
                path.endswith("/rfrp-backup") for path in files), f"Unexpected program list in {filename}")
            shutil.copyfile(package, OUT / filename)


if __name__ == "__main__":
    cli = argparse.ArgumentParser()
    cli.add_argument("format", choices=["deb", "rpm"])
    build(cli.parse_args().format)

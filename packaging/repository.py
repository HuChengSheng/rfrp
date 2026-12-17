"""Prepare a complete signed APT and DNF site from a verified stable release."""
import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

from release import linux_packages, required, run

PUBLIC_KEY = Path(__file__).with_name("rfrp.asc")
TAG = re.compile(r"v[0-9]+\.[0-9]+\.[0-9]+")


def fetch(bootstrap):
    releases = json.loads(subprocess.check_output([
        "gh", "api", "--paginate", "--slurp",
        "repos/{owner}/{repo}/releases?per_page=100",
    ]))
    tags = [r["tag_name"] for page in releases for r in page
            if not r["draft"] and not r["prerelease"] and TAG.fullmatch(r["tag_name"])]
    if bootstrap:
        required(not tags, "Cannot replace published packages with empty indexes")
        return
    required(tags, "No stable release to distribute")
    latest = max(tags, key=lambda t: tuple(map(int, t[1:].split("."))))
    if os.environ.get("GITHUB_REF_TYPE") == "tag":
        required(latest == os.environ["GITHUB_REF_NAME"], "Refusing an older release")
    run("gh", "release", "download", latest, "--dir", "dist", "--pattern", "*.deb",
        "--pattern", "*.rpm", "--pattern", "rfrp_sha256_checksums.txt")
    print(latest)


def verify(tag, source):
    required(TAG.fullmatch(tag), "Expected a stable release tag")
    expected = {name for fmt in ("deb", "rpm") for name in linux_packages(tag[1:], fmt).values()}
    manifest = "rfrp_sha256_checksums.txt"
    required({p.name for p in source.iterdir()} == expected | {manifest}, "Unexpected package set")
    sums = (source / manifest).read_text(encoding="ascii").splitlines()
    for name in expected:
        package = source / name
        required(package.is_file() and not package.is_symlink(), "Invalid package")
        with package.open("rb") as f:
            digest = hashlib.file_digest(f, "sha256").hexdigest()
        required([s for s in sums if s.endswith("  " + name)] == [f"{digest}  {name}"],
                 f"Invalid checksum for {name}")


def fingerprint():
    listing = subprocess.check_output(["gpg", "--batch", "--with-colons", "--show-keys",
                                       PUBLIC_KEY], text=True)
    return next(row.split(":")[9] for row in listing.splitlines() if row.startswith("fpr:"))


def sign(key, data, signature, clear=False):
    run("gpg", "--batch", "--local-user", key, "--digest-algo", "SHA256", "--armor",
        "--output", signature, "--clearsign" if clear else "--detach-sign", data)
    run("gpg", "--batch", "--verify", signature, *([] if clear else [data]))


def apt(root, key):
    dist = root / "dists/bookworm"
    binary = dist / "main/binary-amd64"
    binary.mkdir(parents=True)
    packages = subprocess.check_output(["apt-ftparchive", "packages", "pool"], cwd=root)
    (binary / "Packages").write_bytes(packages)
    (binary / "Packages.gz").write_bytes(gzip.compress(packages, mtime=0))
    settings = {"Origin": "rfrp", "Label": "rfrp", "Suite": "bookworm",
                "Codename": "bookworm", "Architectures": "amd64", "Components": "main"}
    flags = [arg for k, v in settings.items() for arg in ("-o", f"APT::FTPArchive::Release::{k}={v}")]
    release = dist / "Release"
    release.write_bytes(subprocess.check_output(["apt-ftparchive", *flags, "release", "."], cwd=dist))
    sign(key, release, dist / "InRelease", clear=True)
    sign(key, release, dist / "Release.gpg")


def dnf(root, key):
    run("rpmkeys", "--import", PUBLIC_KEY)
    for package in sorted(root.glob("*.rpm")):
        run("rpmsign", "--define", f"_gpg_name {key}", "--define", "__gpg /usr/bin/gpg",
            "--define", "_gpg_digest_algo sha256", "--addsign", package)
        result = subprocess.check_output(["rpmkeys", "--checksig", "-v", package], text=True)
        required("RSA/SHA256 Signature" in result and key[-8:].lower() + ": ok" in result.lower(),
                 "Missing RPM signature")
    run("createrepo_c", "--no-database", root)
    metadata = root / "repodata/repomd.xml"
    sign(key, metadata, metadata.with_suffix(".xml.asc"))


def build(tag, bootstrap, source, site):
    if bootstrap:
        required(not tag and not any(source.iterdir()), "Bootstrap requires an empty input directory")
    else:
        verify(tag, source)
    required(not any(site.iterdir()), "Output directory must be empty")
    key = fingerprint()
    run("gpg", "--batch", "--import", input=sys.stdin.buffer.read())
    required(subprocess.check_output(["gpg", "--armor", "--export", key]).strip()
             == PUBLIC_KEY.read_bytes().replace(b"\r\n", b"\n").strip(), "Signing key mismatch")
    debs, rpms = site / "apt/pool", site / "rpm/el9/x86_64"
    debs.mkdir(parents=True)
    rpms.mkdir(parents=True)
    for target, fmt in ((debs, "deb"), (rpms, "rpm")):
        for p in source.glob("*." + fmt):
            shutil.copyfile(p, target / p.name)
    apt(debs.parent, key)
    dnf(rpms, key)
    shutil.copyfile(PUBLIC_KEY, site / "rfrp.asc")
    template = Path(__file__).with_name("repository.html").read_text(encoding="utf-8")
    status = tag or "Awaiting the first stable release"
    (site / "index.html").write_text(template.replace("@VERSION@", status).replace("@KEY@", key),
                                     encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["fetch", "build"])
    parser.add_argument("--bootstrap", action="store_true")
    parser.add_argument("--tag", default="")
    args = parser.parse_args()
    if args.command == "fetch":
        fetch(args.bootstrap)
    else:
        build(args.tag, args.bootstrap, Path("/dist"), Path("/site"))

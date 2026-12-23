"""Verify and publish only the client and gateway SDKs."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from release import guide, required, version
from sdk_bundle import PACKAGES, stage

ROOT = Path(__file__).resolve().parents[1]
REPO = "https://github.com/HuChengSheng/rfrp"


def check_consumers(folder):
    def check_tree(name, forbidden, *features):
        tree = subprocess.check_output(["cargo", "tree", "--locked", "-p", name,
                                        *features, "--edges", "normal", "--prefix", "none"], cwd=folder, text=True)
        deps = {line.split()[0] for line in tree.splitlines() if line.strip()}
        blocked = deps.intersection(forbidden)
        required(not blocked, f"{' '.join([name, *features])} contains {sorted(blocked)}")

    cli = {"clap", "rfrp-management", "rfrpc", "rfrps", "prometheus-client"}
    client_only = {"s2n-quic", "negotiate-auth"}
    server_only = {"rfrp-server", "russh"}
    check_tree("rfrp-client", cli | server_only)
    check_tree("rfrp-server", cli | client_only)
    # Both engines compile the shared DNS resolver. The server's in-process
    # transport dependency on rfrp-client must still work without either engine.
    check_tree("rfrp-client", cli | client_only | server_only | {"hickory-resolver"},
               "--no-default-features")
    subprocess.run(["cargo", "test", "--locked", "--doc", "-p", "rfrp-client", "-p", "rfrp-server"],
                   cwd=folder, check=True)
    subprocess.run(["cargo", "build", "--locked", "--examples", "-p", "rfrp-client", "-p", "rfrp-server"],
                   cwd=folder, check=True)
    subprocess.run(["cargo", "doc", "--locked", "--no-deps", "-p", "rfrp-client", "-p", "rfrp-server"],
                   cwd=folder, check=True, env=dict(os.environ, RUSTDOCFLAGS="-D warnings"))


def audit(folder, v, output):
    assets = Path(os.environ.get("CARGO_TARGET_DIR", folder / "target")) / "package"
    digests = {}
    if output:
        output.mkdir(parents=True, exist_ok=True)
    for name in PACKAGES:
        prefix = f"{name}-{v}"
        archive = assets / "tmp-crate" / f"{prefix}.crate"
        if not archive.exists():
            archive = assets / f"{prefix}.crate"
        with tarfile.open(archive) as tar:
            required(all("docs" not in Path(e.name).parts for e in tar), f"Unexpected docs in {name}")
            def read(filename):
                return tar.extractfile(f"{prefix}/{filename}").read()
            info = tomllib.loads(read("Cargo.toml").decode())
            required(info["package"]["name"] == name and info["package"]["version"] == v, name)
            required(not info.get("bin") and read("README.md") and read("LICENSE"), name)
            for section in [info, *info.get("target", {}).values()]:
                for group in ("dependencies", "dev-dependencies", "build-dependencies"):
                    for alias, dep in section.get(group, {}).items():
                        pkg = dep.get("package", alias)
                        required("path" not in dep and "git" not in dep and dep.get("version"), pkg)
                        if pkg.startswith(("rfrp", "frp-")) or pkg == "gateway-core":
                            required(name == "rfrp-server" and pkg == "rfrp-client" and
                                     dep["version"] == "=" + v and dep.get("default-features") is False,
                                     f"Unexpected SDK dependency {pkg}")
            role = name.removeprefix("rfrp-")
            required(info["package"]["documentation"] == f"https://docs.rs/{name}", name)
            for lib in ("gtmpl_ng", "gtmpl_value_ng"):
                required(read(f"licenses/{lib}.LICENSE"), "Missing template library license")
            if role == "server":
                required("russh" not in info["dependencies"] and read("licenses/russh.LICENSE"),
                         "Expected a bundled SSH transport with its license")
                for file in ("session.rs", "encrypted.rs"):
                    path = "src/russh/server/" + file
                    required(read(path) == (folder / name / path).read_bytes(), f"Stale SDK module {path}")
            for sample in (f"native_{role}.rs", f"native_{role}.toml"):
                required(read("examples/" + sample) == (ROOT / "sdk/rust" / role / "examples" / sample).read_bytes(),
                         f"Stale {name}/{sample}")
            for filename in ("README.md", "README_zh.md"):
                required(read(filename) == guide(ROOT / "sdk/rust" / role / filename, v),
                         f"Incorrect guide in {name}/{filename}")
                for sample in (f"{role}.rs", f"frp{role[0]}.toml"):
                    required(read("examples/" + sample).strip() in read(filename), f"Stale {name}/{filename}")
        if output:
            shutil.copyfile(archive, output / archive.name)
        digests[name] = hashlib.sha256(archive.read_bytes()).hexdigest()
    print(f"Verified {len(PACKAGES)} Cargo archives, including both SDK guides and examples")
    return digests


def pending_packages(v, digests):
    """Allow retries after partial publication only for the exact same release."""
    pending = []
    for name, digest in digests.items():
        required(name in PACKAGES, f"Unexpected crate name {name}")
        request = Request(f"https://index.crates.io/rf/rp/{name}",
                          headers={"User-Agent": f"rfrp-release/{v} ({REPO})"})
        try:
            with urlopen(request, timeout=20) as response:
                entries = [json.loads(line) for line in response if line.strip()]
        except HTTPError as exc:
            if exc.code != 404:
                raise
            entries = []
        record = next((e for e in entries if e["vers"] == v), None)
        if record is None:
            pending.append(name)
            continue
        required(record["name"] == name and record["cksum"] == digest and not record["yanked"],
                 f"Published {name} {v} differs from this build or has been yanked")
        print(f"Already published and verified {name} {v}")
    return pending


def compare_verified(folder, v, digests):
    required(set(digests) == {"rfrp-client", "rfrp-server"}, "Expected both SDKs")
    required({p.name for p in folder.iterdir()} == {f"{n}-{v}.crate" for n in digests},
             "Unexpected SDK artifacts")
    for name, digest in digests.items():
        path = folder / f"{name}-{v}.crate"
        required(hashlib.sha256(path.read_bytes()).hexdigest() == digest, f"Archive changed for {name}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--publish", action="store_true")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--verified", type=Path)
    args = parser.parse_args()
    v = version()
    token = os.environ.pop("CARGO_REGISTRY_TOKEN", None)
    if args.publish:
        required(token and args.verified and os.environ.get("GITHUB_REF") == "refs/heads/main"
                 and os.environ.get("SDK_TAG") == f"v{v}" and "-" not in v,
                 "Publishing requires main, a matching stable SDK tag and a registry credential")
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        stage(ROOT, folder, v)
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=folder))
        required(sorted(p["name"] for p in metadata["packages"]) == ["rfrp-client", "rfrp-server"],
                 "SDK workspace must contain exactly the two public packages")
        subprocess.run(["cargo", "metadata", "--format-version", "1"], cwd=folder,
                       stdout=subprocess.DEVNULL, check=True)
        if not args.publish:
            check_consumers(folder)
        command = ["cargo", "publish", "--locked", "--registry", "crates-io"]
        subprocess.run([*command, "-p", "rfrp-client", "-p", "rfrp-server", "--dry-run",
                        *(["--no-verify"] if args.publish else [])], cwd=folder, check=True)
        digests = audit(folder, v, args.output)
        if args.publish:
            compare_verified(args.verified, v, digests)
            pending = pending_packages(v, digests)
            if pending:
                required(set(pending) <= {"rfrp-client", "rfrp-server"}, "Unexpected publish command")
                selection = [arg for name in pending for arg in ("-p", name)]
                # Only the exact artifacts compiled by the credential-free check job may be uploaded.
                subprocess.run([*command, *selection, "--no-verify"], cwd=folder, check=True,
                               env=dict(os.environ, CARGO_REGISTRY_TOKEN=token))


if __name__ == "__main__":
    main()

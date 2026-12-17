"""Stage the embedded SDK dependency graph in a private build directory for Cargo."""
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

from release import required, version

ROOT = Path(__file__).resolve().parents[1]
REPO = "https://github.com/HuChengSheng/rfrp"

# Use project-owned package names. Dependency aliases keep the Rust imports intact.
PACKAGES = {
    "vendor/gtmpl_value_ng": ("rfrp-gtmpl-value", "Template values for rfrp configuration"),
    "vendor/gtmpl-ng": ("rfrp-gtmpl", "Template expansion for rfrp configuration"),
    "libs/json": ("rfrp-json", "JSON handling for rfrp"),
    "libs/config": ("rfrp-config", "Configuration and logging for rfrp"),
    "libs/auth": ("rfrp-auth", "Authentication for rfrp tunnels"),
    "libs/proxy": ("rfrp-proxy", "Proxy connectors for rfrp"),
    "libs/http": ("rfrp-http", "HTTP routing and forwarding for rfrp"),
    "libs/wire": ("rfrp-wire", "Wire protocols and virtual connections for rfrp"),
    "libs/gateway": ("rfrp-gateway-core", "Port leases and gateway resources for rfrp"),
    "libs/native": ("rfrp-native", "Native tunnel transport and session support for rfrp"),
    "libs/client-state": ("rfrp-client-state", "Client lifecycle types for rfrp"),
    "client": ("rfrp-client-engine", "Embedded engine for the rfrp client SDK"),
    "server": ("rfrp-server-engine", "Embedded engine for the rfrp gateway SDK"),
    "sdk/rust/client": ("rfrp-client", "Embed an rfrp client in a Tokio application"),
    "sdk/rust/server": ("rfrp-server", "Embed an rfrp gateway in a Tokio application"),
}


def read_manifest(directory):
    return tomllib.loads((ROOT / directory / "Cargo.toml").read_text(encoding="utf-8"))


def stage(folder, v):
    workspace = read_manifest("")["workspace"]
    paths = {read_manifest(p)["package"]["name"]: info[0] for p, info in PACKAGES.items()}
    required(len(paths) == len(set(paths.values())) == len(PACKAGES), "Duplicate SDK packages")
    # This workspace has only libraries, no management APIs, CLI binaries or private dependencies.
    deps = []
    for alias, name in paths.items():
        rename = "" if alias == name else f'package = "{name}", '
        deps.append(f'{alias} = {{ {rename}version = "={v}", path = "{name}" }}')
    deps.append('portable-atomic = ' + json.dumps(workspace["dependencies"]["portable-atomic"]))
    (folder / "Cargo.toml").write_text(
        '[workspace]\nresolver = "2"\nmembers = ' + json.dumps(list(paths.values())) +
        '\n\n[workspace.dependencies]\n' + "\n".join(deps) + "\n", encoding="utf-8")
    shutil.copyfile(ROOT / "Cargo.lock", folder / "Cargo.lock")
    for path, (name, description) in PACKAGES.items():
        src, dest = ROOT / path, folder / name
        package = read_manifest(path)["package"]
        if not path.startswith("vendor/"):
            required(package["version"] == v, f"Update {path} to {v} before publishing")
        dest.mkdir()
        shutil.copytree(src / "src", dest / "src", ignore=shutil.ignore_patterns(
            "main.rs", "target", "node_modules", ".git", "*.pem", "*.key", "*.log"))
        shutil.copyfile(src / "LICENSE" if (src / "LICENSE").exists() else ROOT / "LICENSE",
                        dest / "LICENSE")
        # Take the dependency tables from the checked-in manifest, retaining target-specific flags.
        base = (src / "Cargo.toml").read_text(encoding="utf-8")
        body = base[base.index("[dependencies]"):]
        body = body.replace('gtmpl_value_ng = { path = "../gtmpl_value_ng" }',
                            "gtmpl_value_ng.workspace = true")
        if path in ("client", "server", "libs/native"):
            cli_only = {"clap", "rpassword", "toml_edit", "rfrp-management"}
            body = "\n".join(line for line in body.splitlines()
                             if not ("optional = true" in line and line.partition("=")[0].strip() in cli_only))
            feature = "identity-cli" if path == "libs/native" else "standalone"
            body += f"""\n\n[lints.rust]
unexpected_cfgs = {{ level = "warn", check-cfg = ['cfg(feature, values("{feature}"))'] }}
"""
        metadata = ""
        if path.startswith("sdk/"):
            metadata = f'''documentation = "{package["documentation"]}"
keywords = ["rfrp", "tunnel", "proxy", "tokio", "networking"]
categories = ["network-programming", "asynchronous"]
'''
        manifest = f"""[package]
name = "{name}"
version = "{v}"
edition = "{package['edition']}"
description = "{description}"
repository = "{REPO}"
license = "MIT"
publish = ["crates-io"]
autobins = false
readme = "README.md"
include = ["/src/", "/LICENSE", "/README.md", "/README_zh.md", "/examples/"]
{metadata}

""" + body
        required("path =" not in body, f"Unversioned path in {path}")
        (dest / "Cargo.toml").write_text(manifest, encoding="utf-8")
        if path.startswith("sdk/"):
            for filename in ("README.md", "README_zh.md"):
                shutil.copyfile(src / filename, dest / filename)
            (dest / "examples").mkdir()
            role = src.name
            for filename in (f"{role}.rs", f"frp{role[0]}.toml"):
                shutil.copyfile(src / "examples" / filename, dest / "examples" / filename)
        else:
            intro = f"# {name}\n\n{description}.\n\n"
            intro += (f"Internal dependency of [rfrp-client]({REPO}/tree/main/sdk/rust/client) "
                      f"and [rfrp-server]({REPO}/tree/main/sdk/rust/server). "
                      "Use the SDK crates for the supported application API.")
            (dest / "README.md").write_text(intro + f"\n\n[Source]({REPO}/tree/main/{path})\n", encoding="utf-8")


def check_consumers(folder):
    for role, opposite in (("client", "server"), ("server", "client")):
        tree = subprocess.check_output(["cargo", "tree", "--locked", "-p", "rfrp-" + role,
                                        "--edges", "normal", "--prefix", "none"], cwd=folder, text=True)
        deps = {line.split()[0] for line in tree.splitlines() if line.strip()}
        forbidden = {"clap", "rfrp-management", "rfrp-" + opposite, "rfrp-" + opposite + "-engine"}
        required(not deps.intersection(forbidden), f"{role} contains {deps.intersection(forbidden)}")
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
    for path, (name, _) in PACKAGES.items():
        prefix = f"{name}-{v}"
        archive = assets / "tmp-crate" / f"{prefix}.crate"
        if not archive.exists():
            archive = assets / f"{prefix}.crate"
        with tarfile.open(archive) as tar:
            def read(filename):
                return tar.extractfile(f"{prefix}/{filename}").read()
            info = tomllib.loads(read("Cargo.toml").decode())
            required(info["package"]["name"] == name and info["package"]["version"] == v, name)
            required(not info.get("bin") and read("README.md") and read("LICENSE"), name)
            for dep in info.get("dependencies", {}).values():
                required("path" not in dep and "git" not in dep and dep.get("version"), name)
            if path.startswith("sdk/"):
                role = Path(path).name
                required(info["package"]["documentation"] == f"https://docs.rs/{name}", name)
                for filename in ("README.md", "README_zh.md"):
                    for sample in (f"{role}.rs", f"frp{role[0]}.toml"):
                        required(read("examples/" + sample).strip() in read(filename), f"Stale {path}/{filename}")
        if output:
            shutil.copyfile(archive, output / archive.name)
        digests[name] = hashlib.sha256(archive.read_bytes()).hexdigest()
    print(f"Verified {len(PACKAGES)} Cargo archives, including both SDK guides and examples")
    return digests


def pending_packages(v, digests):
    """Allow retries after partial publication only for the exact same release."""
    pending = []
    for name, digest in digests.items():
        required(name.startswith("rfrp-"), f"Unexpected crate name {name}")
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


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--publish", action="store_true")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    v = version()
    token = os.environ.pop("CARGO_REGISTRY_TOKEN", None)
    if args.publish:
        required(token and os.environ.get("GITHUB_REF") == f"refs/tags/v{v}" and "-" not in v,
                 "Publishing requires a matching stable tag and a registry credential")
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        stage(folder, v)
        subprocess.run(["cargo", "metadata", "--format-version", "1"], cwd=folder,
                       stdout=subprocess.DEVNULL, check=True)
        check_consumers(folder)
        command = ["cargo", "publish", "--locked", "--registry", "crates-io"]
        subprocess.run([*command, "--workspace", "--dry-run"], cwd=folder, check=True)
        digests = audit(folder, v, args.output)
        if args.publish:
            pending = pending_packages(v, digests)
            if pending:
                selection = [arg for name in pending for arg in ("-p", name)]
                # The full dry run above already built and verified each archive without a token.
                subprocess.run([*command, *selection, "--no-verify"], cwd=folder, check=True,
                               env=dict(os.environ, CARGO_REGISTRY_TOKEN=token))


if __name__ == "__main__":
    main()

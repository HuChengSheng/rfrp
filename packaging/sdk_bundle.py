"""Assemble two normal library crates. The CLI workspace stays private."""
import json
from pathlib import Path
import re
import shutil
import tomllib

from release import guide, required

PACKAGES = ("rfrp-client", "rfrp-server")
SSH = "vendor/russh"
SSH_ALIASES = {"rand": "ssh_rand", "sha2": "ssh_sha2"}
SHARED = ("vendor/gtmpl_value_ng", "vendor/gtmpl-ng", "libs/json", "libs/config",
          "libs/auth", "libs/proxy", "libs/http", "libs/wire", "libs/gateway", "libs/native")
CLI_MODULES = {"client": {"direct", "quick", "directory", "native_admin", "reload"},
               "server": {"dashboard", "dash", "cli", "bootstrap"}, "libs/native": {"identity"}}


def read(path):
    return tomllib.loads((path / "Cargo.toml").read_text(encoding="utf-8"))


def merge(target, name, spec):
    spec = {"version": spec} if isinstance(spec, str) else dict(spec)
    required(set(spec) <= {"version", "features", "default-features", "package"} and spec.get("version"),
             f"Review external dependency {name}")
    old = target.setdefault(name, spec)
    if old["version"] != spec["version"]:
        # The native library and the two engines specify different patch minima.
        versions = {old["version"], spec["version"]}
        required((name == "windows-sys" and versions == {"0.61", "0.61.2"})
                 or (name == "zeroize" and versions <= {"1", "1.7", "1.9.2"})
                 or (name == "tokio" and versions == {"1", "1.17.0"})
                 or (name == "subtle" and versions == {"2", "2.4"}),
                 f"Incompatible requirements for {name}: {versions}")
        old["version"] = max(versions, key=len)
    if old.get("default-features", True) or spec.get("default-features", True):
        old.pop("default-features", None)
    features = set(old.get("features", [])) | set(spec.get("features", []))
    if features:
        old["features"] = sorted(features)


def dependencies(root, paths, role, v):
    workspace = read(root)["workspace"]["dependencies"]
    tables = {"dependencies": {}}
    internal = {read(root / path)["package"]["name"] for path in paths}
    for path in paths:
        manifest = read(root / path)
        if path == SSH:
            # Cargo cannot publish private path dependencies. Resolve only
            # the SSH features enabled by the gateway in this workspace.
            deps = manifest["dependencies"]
            for feature in workspace["russh"]["features"]:
                for entry in manifest["features"][feature]:
                    if entry.startswith("dep:"):
                        deps[entry[4:]].pop("optional", None)
                    else:
                        name, flag = entry.split("/")
                        deps[name].setdefault("features", []).append(flag)
            for name, alias in SSH_ALIASES.items():
                deps[alias] = dict(deps.pop(name), package=name)
        groups = {"dependencies": manifest["dependencies"]}
        for cfg, group in manifest.get("target", {}).items():
            groups[f"target.'{cfg}'.dependencies"] = group["dependencies"]
        for section, deps in groups.items():
            table = tables.setdefault(section, {})
            for name, spec in deps.items():
                if role == "server" and name == "thiserror" and path.startswith("vendor/gtmpl"):
                    # Derive macros resolve thiserror by its canonical name.
                    spec = read(root / SSH)["dependencies"]["thiserror"]
                if isinstance(spec, dict) and spec.get("optional"):
                    continue
                if name in internal:
                    continue
                if isinstance(spec, dict) and spec.get("workspace"):
                    spec = workspace[name]
                merge(table, name, spec)
    dev = tables["dev-dependencies"] = {}
    merge(dev, "tokio", {"version": "1", "features": ["test-util"]})
    for name, spec in read(root / "sdk/rust" / role)["dev-dependencies"].items():
        if name not in PACKAGES:
            merge(dev, name, spec)
    if role == "client":
        # Keep the shared in-process transport types available to server-only hosts.
        optional = set()
        for key, table in tables.items():
            if key == "dev-dependencies":
                continue
            for name, spec in table.items():
                if name not in ("tokio", "anyhow"):
                    optional.add("dep:" + name)
                    spec["optional"] = True
        tables["features"] = {"default": ["client"], "client": sorted(optional)}
        # Only the in-process channel needs to compile when the gateway is used alone.
        tokio = tables["dependencies"]["tokio"]
        shared = {"io-util", "sync"}
        tables["features"]["client"].extend("tokio/" + f for f in sorted(set(tokio["features"]) - shared))
        tokio["features"] = sorted(shared)
    else:
        tables["dependencies"]["rfrp-client"] = {
            "path": "../rfrp-client", "version": "=" + v, "default-features": False}
    lines = []
    for section, entries in tables.items():
        lines.append(f"\n[{section}]")
        for name, values in sorted(entries.items()):
            if isinstance(values, dict):
                value = "{ " + ", ".join(f"{k} = {json.dumps(val)}" for k, val in values.items()) + " }"
            else:
                value = json.dumps(values)
            lines.append(f"{name} = {value}")
    return "\n".join(lines)


def bundle_module(src, dest, path, module, names, role):
    """Relocate workspace crate paths only in the staged copy, including serde paths."""
    excluded = CLI_MODULES.get(path, set())
    aliases = () if path == SSH else names
    paths = re.compile(r"\b(" + "|".join(["crate", *aliases]) + r")(?=::)")
    if path == SSH:
        enabled = read(src.parents[2])["workspace"]["dependencies"]["russh"]["features"]
        ssh_version = read(src.parent)["package"]["version"]
    for file in sorted(src.rglob("*")):
        rel = file.relative_to(src)
        if (not file.is_file() or rel == Path("main.rs") or rel.parts[0].split(".")[0] in excluded
                or file.suffix not in (".rs", ".json")):
            continue
        out = dest / ("mod.rs" if rel == Path("lib.rs") else rel)
        out.parent.mkdir(parents=True, exist_ok=True)
        if rel == Path("virtual_link.rs") and path == "libs/wire":
            continue
        if file.suffix != ".rs":
            shutil.copyfile(file, out)
            continue
        source = file.read_text(encoding="utf-8")
        if path == SSH:
            # Keep these features private so consumers cannot change the
            # gateway algorithm set through Cargo feature unification.
            source = re.sub(r'\bfeature\s*=\s*"([^"]+)"',
                            lambda m: "all()" if m[1] in enabled else "any()", source)
            source = re.sub(r"\b(rand|sha2)(?=::)", lambda m: SSH_ALIASES[m[1]], source)
            source = source.replace("#![allow(macro_expanded_macro_exports_accessed_by_absolute_paths)]", "")
            source = source.replace('env!("CARGO_PKG_NAME")', '"russh"').replace(
                'env!("CARGO_PKG_VERSION")', json.dumps(ssh_version))
        if path.startswith("vendor/"):
            # The upstream doctests use the original, separately published library names.
            source = re.sub(r"(?m)^([ \t]*)//[/!]", r"\1//", source)
            # Template-specific unit tests need the upstream derive crate, outside the SDK.
            source = source.replace("#[cfg(test)]", "#[cfg(any())]")
        if path == "vendor/gtmpl-ng" and rel == Path("funcs.rs"):
            source = source.replace("#[macro_export]", "#[allow(unused_macros)]")
            source = source.replace('```\nuse gtmpl_ng::template;', '```text\nuse gtmpl_ng::template;')
        source = paths.sub(lambda m: "crate::" + (module if m[0] == "crate" else m[0]), source)
        if path == "libs/wire" and rel == Path("lib.rs"):
            origin = "crate" if role == "client" else "rfrp_client"
            source = source.replace("pub mod virtual_link;", f"pub use {origin}::virtual_link;")
        out.write_text(source, encoding="utf-8")


def stage(root, folder, v):
    (folder / "Cargo.toml").write_text(
        '[workspace]\nresolver = "2"\nmembers = ' + json.dumps(PACKAGES) + "\n", encoding="utf-8")
    shutil.copyfile(root / "Cargo.lock", folder / "Cargo.lock")
    for name in PACKAGES:
        role = name.removeprefix("rfrp-")
        sdk = root / "sdk/rust" / role
        dest = folder / name
        src = dest / "src"
        src.mkdir(parents=True)
        paths = (*SHARED, "libs/client-state", role) if role == "client" else (*SHARED, SSH, role)
        modules = {p: read(root / p)["package"]["name"].replace("-", "_") for p in paths}
        package = read(sdk)["package"]
        required(package["name"] == name and package["version"] == v, f"Unexpected SDK identity {name}")
        manifest = f'''[package]
name = "{name}"
version = "{v}"
edition = "{'2024' if role == 'server' else '2021'}"
description = "{package["description"]}"
repository = "{package["repository"]}"
documentation = "{package["documentation"]}"
license = "MIT"
readme = "README.md"
publish = ["crates-io"]
autobins = false
keywords = ["rfrp", "tunnel", "proxy", "tokio", "networking"]
categories = ["network-programming", "asynchronous"]
include = ["/src/", "/licenses/", "/LICENSE", "/README.md", "/README_zh.md", "/examples/"]

[lints.rust]
unexpected_cfgs = {{ level = "warn", check-cfg = ['cfg(feature, values("standalone","identity-cli","gtmpl_dynamic_template","gtmpl_value_compat","helm-functions","mows-functions","all-functions","serde"))'] }}
'''
        (dest / "Cargo.toml").write_text(manifest + dependencies(root, paths, role, v) + "\n", encoding="utf-8")
        for file in ("README.md", "README_zh.md"):
            (dest / file).write_bytes(guide(sdk / file, v))
        shutil.copyfile(root / "LICENSE", dest / "LICENSE")
        (dest / "licenses").mkdir()
        (dest / "examples").mkdir()
        for file in (f"{role}.rs", f"frp{role[0]}.toml", f"native_{role}.rs", f"native_{role}.toml"):
            shutil.copyfile(sdk / "examples" / file, dest / "examples" / file)
        api = (sdk / "src/lib.rs").read_text(encoding="utf-8")
        docs, exports = api.split("#![forbid(unsafe_code)]")
        gate = '#[cfg(feature = "client")]\n' if role == "client" else ""
        if role == "client":
            shutil.copyfile(root / "libs/wire/src/virtual_link.rs", src / "virtual_link.rs")
            link = "pub use rfrpc::{virtual_link, VirtualConnector, VirtualListener};"
            required(exports.count(link) == 1, "Review client SDK link exports")
            exports = ('pub mod virtual_link;\npub use virtual_link::{VirtualConnector, VirtualListener};\n'
                       + gate + exports.replace(link, "").strip() + "\n")
        declarations = []
        for path, module in modules.items():
            bundle_module(root / path / "src", src / module, path, module, modules.values(), role)
            if path.startswith("vendor/"):
                shutil.copyfile(root / path / "LICENSE", dest / "licenses" / (module + ".LICENSE"))
            declarations.append(gate + "#[allow(dead_code, unused_imports)]\nmod " + module + ";")
        (src / "lib.rs").write_text(docs + "#![cfg_attr(not(windows), forbid(unsafe_code))]\n" +
                                    "\n".join(declarations) + "\n" + exports, encoding="utf-8")

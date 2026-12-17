"""Mirror the immutable GHCR release index to Docker Hub without rebuilding layers."""
import hashlib
import json
import os
import re
import subprocess

from publish import gh_json
from release import IMAGES, required, run


def inspect(image, option="--raw", missing_ok=False):
    result = subprocess.run(["skopeo", "inspect", option, "docker://" + image],
                            capture_output=True, timeout=90)
    if result.returncode:
        error = result.stderr.decode(errors="replace")
        if missing_ok and "manifest unknown" in error.lower():
            return None
        raise SystemExit(error)
    return result.stdout


def check_index(source, version, sha):
    index = inspect(f"{source}:{version}")
    digest = "sha256:" + hashlib.sha256(index).hexdigest()
    platforms = []
    for item in json.loads(index)["manifests"]:
        platform = item["platform"]
        if platform["os"] == "unknown" and platform["architecture"] == "unknown":
            continue  # BuildKit provenance
        arch = platform["architecture"]
        if arch == "arm":
            arch += "/" + platform["variant"]
        required(platform["os"] == "linux", "Unexpected image OS")
        platforms.append(arch)
        config = json.loads(inspect(source + "@" + item["digest"], "--config"))
        labels = config["config"]["Labels"]
        required(labels["org.opencontainers.image.version"] == version and
                 labels["org.opencontainers.image.revision"] == sha, "Image does not match release")
    required(sorted(platforms) == sorted(IMAGES), f"Unexpected platforms: {platforms}")
    return source + "@" + digest, index


def copy(source, dest, index):
    run("skopeo", "copy", "--retry-times", "3", "--all", "--preserve-digests",
        "docker://" + source, "docker://" + dest, timeout=450)
    required(inspect(dest) == index, "Docker Hub index mismatch for " + dest)


def main():
    tag = os.environ["RELEASE_TAG"]
    repo = os.environ["GITHUB_REPOSITORY"]
    required(repo == "HuChengSheng/rfrp" and
             re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+(?:-(?:alpha|beta|rc)\.[0-9]+)?", tag),
             "Expected a published rfrp version tag")
    release = gh_json("api", f"repos/{repo}/releases/tags/{tag}")
    required(release["tag_name"] == tag and not release["draft"], "Release is not public")
    sha = gh_json("api", f"repos/{repo}/commits/{tag}")["sha"]
    version = tag[1:]
    verified = {}
    for role in ("rfrpc", "rfrps"):
        dest = "docker.io/huchengsheng/" + role
        source, index = check_index("ghcr.io/huchengsheng/" + role, version, sha)
        existing = inspect(dest + ":" + version, missing_ok=True)
        required(existing is None or existing == index, "Refusing to overwrite " + dest + ":" + version)
        verified[dest] = source, index, existing
    for dest, (source, index, existing) in verified.items():
        if existing is None:
            copy(source, dest + ":" + version, index)
    if not release["prerelease"] and gh_json("api", f"repos/{repo}/releases/latest")["tag_name"] == tag:
        for dest, (source, index, _) in verified.items():
            if inspect(dest + ":latest", missing_ok=True) != index:
                copy(source, dest + ":latest", index)


if __name__ == "__main__":
    main()

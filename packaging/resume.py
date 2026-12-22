"""Recover completed release jobs from an unchanged source tree after a runner outage."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import zipfile

from release import OUT, PLATFORMS, archive_name, linux_packages, required, resume_platforms, version


def api(path):
    return json.loads(subprocess.check_output(["gh", "api", "repos/{owner}/{repo}/" + path]))


def source_commit():
    tag = os.environ["RESUME_TAG"]
    required(os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch"
             and os.environ.get("GITHUB_REF") == "refs/heads/main"
             and tag == "v" + version() and "-" not in tag, "Expected the matching stable tag on main")
    sha = api("commits/" + tag)["sha"]
    required(re.fullmatch("[a-f0-9]{40}", sha), "Unexpected commit")
    changes = subprocess.check_output(["git", "diff", "--name-only", sha, "HEAD"], text=True)
    allowed = {".github/workflows/release.yml", "packaging/release.py", "packaging/bsd_arm64.py",
               "packaging/resume.py", "packaging/publish.py", "packaging/bsd_check.sh"}
    required(set(changes.splitlines()) <= allowed, "Release sources differ from the tag")
    return sha


def recovered(sha, tag):
    repo = os.environ["GITHUB_REPOSITORY"]
    runs = api(f"actions/workflows/release.yml/runs?head_sha={sha}&per_page=100")["workflow_runs"]
    found = {}
    for run in sorted(runs, key=lambda r: r["event"] != "push"):
        if not (run["head_sha"] == sha and run["head_repository"]["full_name"] == repo
                and run["status"] == "completed" and run["path"] == ".github/workflows/release.yml"
                and (run["event"], run["head_branch"]) in (("push", tag), ("workflow_dispatch", "main"))):
            continue
        prefix = f'actions/runs/{run["id"]}/'
        successful = {j["name"] for j in api(prefix + "jobs?per_page=100")["jobs"]
                      if j["conclusion"] == "success" and j["head_sha"] == sha}
        for artifact in api(prefix + "artifacts?per_page=100")["artifacts"]:
            name = artifact["name"].removeprefix("package-")
            job = "source" if name == "distributions" else "Build " + name
            if (artifact["name"].startswith("package-") and job in successful and not artifact["expired"]
                    and artifact["workflow_run"]["head_sha"] == sha):
                found.setdefault(name, artifact)
    return found


def restore(artifact, expected):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "artifact.zip"
        with path.open("wb") as out:
            subprocess.run(["gh", "api", f'repos/{{owner}}/{{repo}}/actions/artifacts/{artifact["id"]}/zip'],
                           check=True, stdout=out, timeout=180)
        with path.open("rb") as f:
            digest = hashlib.file_digest(f, "sha256").hexdigest()
        required("sha256:" + digest == artifact["digest"], "Artifact digest mismatch")
        with zipfile.ZipFile(path) as z:
            required(set(z.namelist()) == expected and len(z.namelist()) == len(expected),
                     f"Unexpected contents of {artifact['name']}")
            for filename in expected:
                with z.open(filename) as src, (OUT / filename).open("xb") as dst:
                    shutil.copyfileobj(src, dst)
        print(f'Restored {artifact["name"]} from run {artifact["workflow_run"]["id"]}', flush=True)


def main():
    v = version()
    sha = source_commit()
    artifacts = recovered(sha, "v" + v)
    rebuild = resume_platforms()
    expected = {n: {archive_name(n)} for n in PLATFORMS if n not in rebuild}
    expected["distributions"] = {f"rfrp_{v}_obs.tar.gz"}
    for fmt in ("deb", "rpm"):
        expected["distributions"].update(linux_packages(v, fmt).values())
    required(expected.keys() <= artifacts.keys(), f"Missing successful jobs: {expected.keys() - artifacts.keys()}")
    OUT.mkdir(exist_ok=True)
    for name, files in expected.items():
        restore(artifacts[name], files)


if __name__ == "__main__":
    main()

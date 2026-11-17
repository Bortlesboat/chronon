#!/usr/bin/env python3
"""Validate the source and distribution contracts for GitHub releases."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RELEASE_TAG = re.compile(
    r"^v(?P<version>(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))$"
)
EXPECTED_TARGETS = {
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
}


def fail(message: str) -> None:
    raise SystemExit(message)


def load_toml(path: Path) -> dict:
    with path.open("rb") as stream:
        return tomllib.load(stream)


def git(*arguments: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *arguments],
        cwd=ROOT,
        check=check,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def github_resource_exists(path: str) -> bool:
    repository = os.environ.get("GITHUB_REPOSITORY")
    token = os.environ.get("GITHUB_TOKEN")
    if not repository or not token:
        fail("GitHub Actions tag checks require GITHUB_REPOSITORY and GITHUB_TOKEN")

    request = urllib.request.Request(
        f"https://api.github.com/repos/{repository}/{path}",
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            json.load(response)
        return True
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return False
        fail(f"GitHub availability check failed with HTTP {error.code}")
    except urllib.error.URLError as error:
        fail(f"GitHub availability check failed: {error.reason}")


def validate_structure() -> str:
    required_paths = [
        "Cargo.toml",
        "Cargo.lock",
        "pyproject.toml",
        "python/chronon",
        "LICENSE",
    ]
    missing = [path for path in required_paths if not (ROOT / path).exists()]
    if missing:
        fail(f"required release paths are missing: {', '.join(missing)}")

    cargo = load_toml(ROOT / "Cargo.toml")
    python = load_toml(ROOT / "pyproject.toml")
    dist = load_toml(ROOT / "dist-workspace.toml")

    cargo_version = cargo["workspace"]["package"]["version"]
    python_project = python["project"]
    if "version" in python_project:
        python_version = python_project["version"]
    elif "version" in python_project.get("dynamic", []):
        maturin_manifest = ROOT / python["tool"]["maturin"]["manifest-path"]
        python_cargo = load_toml(maturin_manifest)
        if python_cargo["package"].get("version") != {"workspace": True}:
            fail("the dynamic Python version must inherit the Cargo workspace version")
        python_version = cargo_version
    else:
        fail("the Python distribution must declare a static or dynamic version")
    if cargo_version != python_version:
        fail(
            f"Cargo version {cargo_version} does not match Python version {python_version}"
        )

    if cargo["package"]["name"] != "chronon-profiler":
        fail("the root Cargo package must be named chronon-profiler")
    binaries = {(item["name"], item["path"]) for item in cargo.get("bin", [])}
    if ("chronon", "src/main.rs") not in binaries:
        fail("Cargo must keep the chronon binary at src/main.rs")
    if python["project"]["name"] != "chronon-profiler":
        fail("the Python distribution must be named chronon-profiler")
    if python["tool"]["maturin"]["module-name"] != "chronon._native":
        fail("the Python extension must remain chronon._native")

    wheel_builds = set(python["tool"]["cibuildwheel"]["build"].split())
    required_wheel_builds = {"cp312-*", "cp313-*", "cp314-*"}
    if not required_wheel_builds.issubset(wheel_builds):
        fail("cibuildwheel must retain CPython 3.12, 3.13, and 3.14 support")

    if (
        cargo["workspace"]["package"]["repository"]
        != "https://github.com/hudson-trading/chronon"
    ):
        fail("Cargo repository metadata must point at hudson-trading/chronon")

    dist_config = dist["dist"]
    if set(dist_config["targets"]) != EXPECTED_TARGETS:
        fail("release targets must remain the reviewed Linux/macOS matrix")
    if dist_config.get("github-attestations") is not False:
        fail("private Team repositories cannot enable GitHub artifact attestations")
    for manifest in [ROOT / "Cargo.toml", *ROOT.glob("crates/chronon-*/Cargo.toml")]:
        package = load_toml(manifest)
        if package["package"].get("publish") is False:
            continue
        tables = [package, *package.get("target", {}).values()]
        for table in tables:
            for name, dependency in table.get("dependencies", {}).items():
                if isinstance(dependency, dict) and "path" in dependency:
                    if dependency.get("version") != f"={cargo_version}":
                        fail(
                            f"{manifest}: {name} must use workspace version ={cargo_version}"
                        )
    if python["build-system"]["build-backend"] != "chronon_build":
        fail("Python builds must include the native CLI through chronon_build")

    tracked_lockfile = git("ls-files", "--error-unmatch", "Cargo.lock", check=False)
    if tracked_lockfile.returncode != 0:
        fail("Cargo.lock must remain committed")

    return cargo_version


def validate_release(tag: str, version: str, check_tag_availability: bool) -> None:
    match = RELEASE_TAG.fullmatch(tag)
    if not match:
        fail("release tag must have the exact form vX.Y.Z")
    if match.group("version") != version:
        fail(f"release tag {tag} does not match project version {version}")

    changelog = (ROOT / "CHANGELOG.md").read_text()
    if not re.search(rf"^## {re.escape(version)}(?:\s|$)", changelog, re.MULTILINE):
        fail(f"CHANGELOG.md does not contain a {version} release section")

    if os.environ.get("GITHUB_ACTIONS") == "true":
        if os.environ.get("GITHUB_EVENT_NAME") != "workflow_dispatch":
            fail("a real release may only run through workflow_dispatch")
        if os.environ.get("GITHUB_REF") != "refs/heads/main":
            fail("a real release must be dispatched from main")

    if check_tag_availability:
        local = git("show-ref", "--verify", "--quiet", f"refs/tags/{tag}", check=False)
        if local.returncode == 0:
            fail(f"tag {tag} already exists locally")
        if os.environ.get("GITHUB_ACTIONS") == "true":
            encoded_tag = urllib.parse.quote(tag, safe="")
            if github_resource_exists(f"git/ref/tags/{encoded_tag}"):
                fail(f"tag {tag} already exists on GitHub")
            if github_resource_exists(f"releases/tags/{encoded_tag}"):
                fail(f"release {tag} already exists on GitHub")
        else:
            remote_names = git("remote").stdout.splitlines()
            remote_name = (
                "hudson-trading" if "hudson-trading" in remote_names else "origin"
            )
            remote = git(
                "ls-remote",
                "--exit-code",
                "--tags",
                remote_name,
                f"refs/tags/{tag}",
                check=False,
            )
            if remote.returncode == 0:
                fail(f"tag {tag} already exists on {remote_name}")
            if remote.returncode not in {0, 2}:
                fail(
                    f"could not check whether {tag} exists on {remote_name}: "
                    f"{remote.stderr.strip()}"
                )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--tag", default="dry-run")
    parser.add_argument("--check-tag-availability", action="store_true")
    arguments = parser.parse_args()

    version = validate_structure()
    if arguments.tag != "dry-run":
        validate_release(arguments.tag, version, arguments.check_tag_availability)
    print(f"release contracts passed for chronon {version} ({arguments.tag})")


if __name__ == "__main__":
    main()

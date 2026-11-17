"""Resume registry publication only when existing artifacts have matching checksums."""

import argparse
import hashlib
import json
import re
import subprocess
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
from pathlib import Path


def registry_json(url):
    request = urllib.request.Request(url, headers={"User-Agent": "chronon-release"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return json.load(response)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return None
        raise


def check_checksum(path, expected):
    if hashlib.sha256(path.read_bytes()).hexdigest() != expected:
        raise SystemExit(
            f"Published content differs from the release artifact: {path.name}"
        )


def prepare_pypi(directory, version):
    release = registry_json(f"https://pypi.org/pypi/chronon-profiler/{version}/json")
    if release is None:
        return
    published = {
        item["filename"]: item["digests"]["sha256"] for item in release["urls"]
    }
    # Check all files before removing any identical uploads from this job's copy.
    existing = [path for path in directory.iterdir() if path.name in published]
    for path in existing:
        check_checksum(path, published[path.name])
    for path in existing:
        path.unlink()
        print(f"Already published: {path.name}", flush=True)


def publish_cargo(directory):
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"],
            text=True,
        )
    )
    packages = [
        p
        for p in metadata["packages"]
        if p["id"] in metadata["workspace_members"] and p["publish"] != []
    ]
    expected = {f"{p['name']}-{p['version']}.crate" for p in packages}
    if {path.name for path in directory.glob("*.crate")} != expected:
        raise SystemExit(
            "Cargo release artifacts do not match the public workspace packages"
        )

    for attempt in range(10):
        pending = []
        for package in packages:
            name, version = package["name"], package["version"]
            release = registry_json(f"https://crates.io/api/v1/crates/{name}/{version}")
            if release is None:
                pending.extend(["--package", name])
            else:
                check_checksum(
                    directory / f"{name}-{version}.crate",
                    release["version"]["checksum"],
                )
                print(f"Already published: {name} {version}", flush=True)
        if not pending:
            return
        # The packages job already compiled these archives. Cargo orders the remaining uploads.
        result = subprocess.run(
            ["cargo", "publish", "--locked", "--no-verify", *pending],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        print(result.stdout, flush=True)
        if result.returncode == 0:
            continue  # Confirm the registry checksums after the upload.
        if "429 Too Many Requests" not in result.stdout or attempt == 9:
            result.check_returncode()
        retry = re.search(r"try again after (.+? GMT)", result.stdout, re.IGNORECASE)
        delay = 600
        if retry:
            delay = max(
                1,
                (
                    parsedate_to_datetime(retry[1]) - datetime.now(timezone.utc)
                ).total_seconds()
                + 1,
            )
        print(f"Registry rate limit. Retry in {delay:.0f} seconds.", flush=True)
        time.sleep(delay)
    raise SystemExit("Registry publication did not complete")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("registry", choices=["pypi", "cargo"])
    parser.add_argument("directory", type=Path)
    parser.add_argument("--version")
    args = parser.parse_args()
    if args.registry == "pypi":
        if not args.version:
            parser.error("--version is required for PyPI")
        prepare_pypi(args.directory, args.version)
    else:
        publish_cargo(args.directory)

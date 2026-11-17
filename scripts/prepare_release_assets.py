#!/usr/bin/env python3
"""Collect and verify the exact files destined for a GitHub release."""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import tarfile
import xml.etree.ElementTree as ET
from pathlib import Path, PurePosixPath

from release_contract import EXPECTED_TARGETS


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def find_one(root: Path, name: str) -> Path:
    matches = [path for path in root.rglob(name) if path.is_file()]
    if len(matches) != 1:
        raise SystemExit(f"expected one {name} under {root}, found {len(matches)}")
    return matches[0]


def verify_checksum(asset: Path, checksum: Path) -> None:
    expected = checksum.read_text().split()[0]
    actual = sha256(asset)
    if actual != expected:
        raise SystemExit(f"checksum mismatch for {asset.name}")


def verify_source_archive(path: Path) -> None:
    required = {"Cargo.toml", "Cargo.lock", "LICENSE", "pyproject.toml"}
    found: set[str] = set()
    python_package = False
    roots: set[str] = set()
    with tarfile.open(path, "r:gz") as archive:
        for member in archive.getmembers():
            member_path = PurePosixPath(member.name)
            if member_path.is_absolute() or ".." in member_path.parts:
                raise SystemExit(f"unsafe source archive member: {member.name}")
            if member.issym() or member.islnk():
                raise SystemExit(f"source archive may not contain links: {member.name}")
            if not member_path.parts:
                continue
            roots.add(member_path.parts[0])
            relative = PurePosixPath(*member_path.parts[1:])
            if str(relative) in required:
                found.add(str(relative))
            if relative.parts[:2] == ("python", "chronon") and member.isfile():
                python_package = True
    if len(roots) != 1:
        raise SystemExit(f"source archive must have one top-level directory: {roots}")
    missing = required - found
    if missing or not python_package:
        raise SystemExit(
            f"source archive contract failure: missing={sorted(missing)}, python/chronon={python_package}"
        )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--plan", type=Path, required=True)
    parser.add_argument("--distrib", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    arguments = parser.parse_args()

    plan = json.loads(arguments.plan.read_text())
    expected = set(plan["artifacts"])
    if not expected:
        raise SystemExit("cargo-dist planned no release artifacts")
    invalid_names = [
        name for name in expected if PurePosixPath(name).name != name or not name
    ]
    if invalid_names:
        raise SystemExit(f"invalid planned artifact names: {sorted(invalid_names)}")
    if arguments.output.exists() and any(arguments.output.iterdir()):
        raise SystemExit(f"output directory is not empty: {arguments.output}")
    arguments.output.mkdir(parents=True, exist_ok=True)

    for name in sorted(expected):
        source = find_one(arguments.distrib, name)
        shutil.copy2(source, arguments.output / name)

    manifest_path = arguments.output / "dist-manifest.json"
    manifest_path.write_text(json.dumps(plan, indent=2, sort_keys=True) + "\n")

    archive_names = {
        name
        for name in expected
        if name.endswith(".tar.gz") and name != "source.tar.gz"
    }
    expected_archives = {
        f"chronon-profiler-{target}.tar.gz" for target in EXPECTED_TARGETS
    }
    if archive_names != expected_archives:
        raise SystemExit(
            f"platform archive set mismatch: {sorted(archive_names ^ expected_archives)}"
        )
    for archive_name in sorted(archive_names):
        verify_checksum(
            arguments.output / archive_name, arguments.output / f"{archive_name}.sha256"
        )

    verify_checksum(
        arguments.output / "source.tar.gz", arguments.output / "source.tar.gz.sha256"
    )
    verify_source_archive(arguments.output / "source.tar.gz")

    unified = arguments.output / "sha256.sum"
    unified_names: set[str] = set()
    for line in unified.read_text().splitlines():
        if not line.strip():
            continue
        digest, filename = line.split(maxsplit=1)
        filename = filename.lstrip("* ")
        asset = arguments.output / filename
        if not asset.is_file() or sha256(asset) != digest:
            raise SystemExit(f"invalid unified checksum entry for {filename}")
        unified_names.add(filename)
    expected_unified_names = archive_names | {"source.tar.gz"}
    if unified_names != expected_unified_names:
        raise SystemExit(
            f"unified checksum set mismatch: {sorted(unified_names ^ expected_unified_names)}"
        )

    sbom = ET.parse(arguments.output / "chronon-profiler.cdx.xml")
    namespace = {"cdx": sbom.getroot().tag.removesuffix("bom").strip("{}")}
    if not sbom.findall(".//cdx:component", namespace):
        raise SystemExit("SBOM contains no components")
    if not sbom.findall(".//cdx:hash", namespace):
        raise SystemExit("SBOM contains no dependency hashes")
    actual = {path.name for path in arguments.output.iterdir() if path.is_file()}
    allowed = expected | {"dist-manifest.json"}
    if actual != allowed:
        raise SystemExit(f"unexpected release assets: {sorted(actual ^ allowed)}")

    print(f"prepared and verified {len(actual)} release assets in {arguments.output}")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Verify one cargo-dist archive on its native build runner."""

from __future__ import annotations

import argparse
import hashlib
import re
import stat
import subprocess
import tarfile
import tempfile
from pathlib import Path, PurePosixPath

REQUIRED_FILES = {"CHANGELOG.md", "LICENSE", "README.md", "chronon"}
GLIBC_VERSION = re.compile(r"GLIBC_(\d+(?:\.\d+)*)")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def version_tuple(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def command_output(*command: str | Path) -> str:
    return subprocess.check_output(command, text=True, stderr=subprocess.STDOUT).strip()


def safe_members(archive: tarfile.TarFile) -> list[tarfile.TarInfo]:
    members = archive.getmembers()
    for member in members:
        path = PurePosixPath(member.name)
        if path.is_absolute() or ".." in path.parts:
            raise SystemExit(f"unsafe archive member: {member.name}")
        if member.issym() or member.islnk():
            raise SystemExit(f"release archives may not contain links: {member.name}")
    return members


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--max-glibc")
    arguments = parser.parse_args()

    checksum_path = arguments.archive.with_name(arguments.archive.name + ".sha256")
    expected_checksum = checksum_path.read_text().split()[0]
    actual_checksum = sha256(arguments.archive)
    if actual_checksum != expected_checksum:
        raise SystemExit(f"checksum mismatch for {arguments.archive.name}")

    with tarfile.open(arguments.archive, "r:gz") as archive:
        members = safe_members(archive)
        files = {
            PurePosixPath(member.name).name for member in members if member.isfile()
        }
        missing = REQUIRED_FILES - files
        if missing:
            raise SystemExit(f"{arguments.archive.name} is missing: {sorted(missing)}")

        binaries = [
            member
            for member in members
            if member.isfile() and PurePosixPath(member.name).name == "chronon"
        ]
        if len(binaries) != 1:
            raise SystemExit(
                f"expected exactly one chronon binary, found {len(binaries)}"
            )
        if not binaries[0].mode & stat.S_IXUSR:
            raise SystemExit("the packaged chronon binary is not executable")

        with tempfile.TemporaryDirectory() as temporary_directory:
            archive.extractall(temporary_directory, members=members, filter="data")
            binary = Path(temporary_directory, binaries[0].name)
            output = command_output(binary, "--version")
            if arguments.version not in output:
                raise SystemExit(f"unexpected version output: {output}")

            if "linux" in arguments.archive.name:
                if "linux-musl" in arguments.archive.name:
                    dynamic = command_output("readelf", "-d", binary)
                    if "(NEEDED)" in dynamic:
                        raise SystemExit(f"static binary has dependencies:\n{dynamic}")
                    program_headers = command_output("readelf", "-l", binary)
                    if "INTERP" in program_headers:
                        raise SystemExit(
                            f"static binary has a dynamic loader:\n{program_headers}"
                        )
                else:
                    linkage = command_output("ldd", binary)
                    if "not found" in linkage:
                        raise SystemExit(f"unresolved Linux library:\n{linkage}")
                if arguments.max_glibc:
                    symbols = command_output("objdump", "-T", binary)
                    required_versions = {
                        version_tuple(match) for match in GLIBC_VERSION.findall(symbols)
                    }
                    if not required_versions:
                        raise SystemExit(
                            "could not determine the binary's glibc baseline"
                        )
                    required = max(required_versions)
                    maximum = version_tuple(arguments.max_glibc)
                    if required > maximum:
                        rendered = ".".join(str(part) for part in required)
                        raise SystemExit(
                            f"binary requires glibc {rendered}, newer than "
                            f"the supported {arguments.max_glibc} baseline"
                        )

    print(f"verified {arguments.archive.name} ({actual_checksum})")


if __name__ == "__main__":
    main()

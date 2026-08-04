#!/usr/bin/env bash
set -euo pipefail

tool="${1:?usage: install_release_tool.sh <dist|cargo-auditable|cargo-cyclonedx|rustup>}"

case "$(uname -s):$(uname -m)" in
  Darwin:arm64) target=aarch64-apple-darwin ;;
  Darwin:x86_64) target=x86_64-apple-darwin ;;
  Linux:aarch64 | Linux:arm64) target=aarch64-unknown-linux-gnu ;;
  Linux:x86_64) target=x86_64-unknown-linux-gnu ;;
  *)
    echo "unsupported release-tool host: $(uname -s) $(uname -m)" >&2
    exit 1
    ;;
esac

case "$tool:$target" in
  dist:aarch64-apple-darwin) checksum=aa343b2ff78ec2981f17a65140250c5ad6062c74072163f68c5c2686d94763a7 ;;
  dist:aarch64-unknown-linux-gnu) checksum=d29bcffeb3f8b0c517b4ce0dd2470926ed5cb0bb29d78c6bdd5f88d76ee14a6a ;;
  dist:x86_64-apple-darwin) checksum=6243464a8389e006b9256ee548bc795638f1a17113c1b6669c0e05ce89fd05c5 ;;
  dist:x86_64-unknown-linux-gnu) checksum=eb52f9fae0d0506774e9f1801c1168f87fa2c87a45e2d64d3ae7c89401929946 ;;
  cargo-auditable:aarch64-apple-darwin) checksum=fade0f3befebce7b54a46edfa31bea27789ea2136c51e662c2922b10f9d6f701 ;;
  cargo-auditable:aarch64-unknown-linux-gnu) checksum=fcf9121e5a0115cb1563852dd532d8c6aec3e84229908c576462c98eb4006521 ;;
  cargo-auditable:x86_64-apple-darwin) checksum=2a1e73d769b2ab6c027178d11c6ba6bf3ad7c1e756910b349b513583da9d52bc ;;
  cargo-auditable:x86_64-unknown-linux-gnu) checksum=fbc6c3779f2f4040578f76e8a77a73ab6d31187e3ef1558ced00dc81d2a0f080 ;;
  cargo-cyclonedx:aarch64-apple-darwin) checksum=4c53dfa21e70b65bf7f8d2592aadde3bcb02c1a40b6ec63b877e5ca65a29e180 ;;
  cargo-cyclonedx:aarch64-unknown-linux-gnu) checksum=7bf131ca5389b07a4f10c182bcf8a5ad339d64408b6f0d8f6834a0bd6120a06a ;;
  cargo-cyclonedx:x86_64-apple-darwin) checksum=59d2a583fa632f8759456c1b531340331255b277386d23c598a3dbbc916fde63 ;;
  cargo-cyclonedx:x86_64-unknown-linux-gnu) checksum=fb8dbee9f182173e062a64a387b21a0badc6fab8b2abf9294973f012972bf6d8 ;;
  rustup:aarch64-unknown-linux-gnu) checksum=e3853c5a252fca15252d07cb23a1bdd9377a8c6f3efa01531109281ae47f841c ;;
  rustup:x86_64-unknown-linux-gnu) checksum=20a06e644b0d9bd2fbdbfd52d42540bdde820ea7df86e92e533c073da0cdd43c ;;
  *)
    echo "$tool does not provide a release binary for $target" >&2
    exit 1
    ;;
esac

case "$tool" in
  dist)
    repository=axodotdev/cargo-dist
    tag=v0.32.0
    archive="cargo-dist-$target.tar.xz"
    binary=dist
    ;;
  cargo-auditable)
    repository=rust-secure-code/cargo-auditable
    tag=v0.7.4
    archive="cargo-auditable-$target.tar.xz"
    binary=cargo-auditable
    ;;
  cargo-cyclonedx)
    repository=CycloneDX/cyclonedx-rust-cargo
    tag=cargo-cyclonedx-0.5.9
    archive="cargo-cyclonedx-$target.tar.xz"
    binary=cargo-cyclonedx
    ;;
  rustup)
    tag=1.28.2
    archive=rustup-init
    binary=rustup-init
    ;;
  *)
    echo "unsupported release tool: $tool" >&2
    exit 1
    ;;
esac

temporary_directory=$(mktemp -d)
trap 'rm -rf "$temporary_directory"' EXIT
archive_path="$temporary_directory/$archive"
if [[ "$tool" == "rustup" ]]; then
  url="https://static.rust-lang.org/rustup/archive/$tag/$target/rustup-init"
else
  url="https://github.com/$repository/releases/download/$tag/$archive"
fi

curl --proto '=https' --tlsv1.2 --fail --location --silent --show-error \
  "$url" --output "$archive_path"

actual_checksum=$(python3 - "$archive_path" <<'PY'
import hashlib
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
digest = hashlib.sha256()
with path.open("rb") as stream:
    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
        digest.update(chunk)
print(digest.hexdigest())
PY
)

if [[ "$actual_checksum" != "$checksum" ]]; then
  echo "checksum mismatch for $archive" >&2
  echo "expected: $checksum" >&2
  echo "actual:   $actual_checksum" >&2
  exit 1
fi

install_directory="${CARGO_HOME:-$HOME/.cargo}/bin"
install -d "$install_directory"
if [[ "$tool" == "rustup" ]]; then
  chmod 0755 "$archive_path"
  CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" \
    "$archive_path" -y --profile minimal --default-toolchain none
  "$install_directory/rustup" set auto-self-update disable
  "$install_directory/rustup" --version
  exit 0
fi

tar -xJf "$archive_path" -C "$temporary_directory"
install -m 0755 "$temporary_directory/${archive%.tar.xz}/$binary" "$install_directory/$binary"
case "$tool" in
  dist) "$install_directory/$binary" --version ;;
  cargo-auditable) echo "installed checksum-verified cargo-auditable 0.7.4" ;;
  cargo-cyclonedx) PATH="$install_directory:$PATH" cargo cyclonedx --version ;;
esac

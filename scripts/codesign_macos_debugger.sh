#!/usr/bin/env bash
set -euo pipefail

if [[ "${OSTYPE:-}" != darwin* ]]; then
  echo "This script is only for macOS." >&2
  exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENTITLEMENTS="$ROOT_DIR/scripts/macos_debugger.entitlements"

if [[ ! -f "$ENTITLEMENTS" ]]; then
  echo "Missing entitlements file: $ENTITLEMENTS" >&2
  exit 1
fi

if [[ "$#" -eq 0 ]]; then
  set -- "$ROOT_DIR/target/release/chronon"
fi

for binary in "$@"; do
  if [[ ! -f "$binary" ]]; then
    echo "Skipping missing binary: $binary" >&2
    continue
  fi

  echo "Codesigning $binary with debugger entitlement"
  codesign --force --sign - --entitlements "$ENTITLEMENTS" "$binary"
done

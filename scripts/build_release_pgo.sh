#!/usr/bin/env bash
set -euo pipefail

target="${1:?usage: build_release_pgo.sh <target> [dist build arguments...]}"
shift
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# cargo-dist sets RUSTFLAGS itself. Encoded flags would silently override them.
if [[ -n "${CARGO_ENCODED_RUSTFLAGS+x}" ]]; then
  echo "unset CARGO_ENCODED_RUSTFLAGS before building a PGO release" >&2
  exit 1
fi

python="${PGO_PYTHON:-$(command -v python3)}"
host=$(rustc -vV | sed -n 's/^host: //p')
llvm_profdata="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata"
if [[ ! -x "$llvm_profdata" ]]; then
  echo "install llvm-tools-preview for the active Rust toolchain" >&2
  exit 1
fi

pgo_root="$PWD/target/release-pgo/$target"
mkdir -p "$pgo_root"
pgo_run=$(mktemp -d "$pgo_root/run.XXXXXX")
mkdir "$pgo_run/raw"
if [[ "$pgo_run" == *[[:space:]]* ]]; then
  echo "the PGO build path must not contain whitespace (cargo-dist uses RUSTFLAGS)" >&2
  exit 1
fi

# Keep compiler flags stable for caching, but collect fresh profiles each run.
# cargo-dist replaces target/distrib archives, even with a different target dir.
profile_file="$pgo_run/raw/%m-%p.profraw"
RUSTFLAGS="${RUSTFLAGS:-} -Cprofile-generate=$pgo_root/raw" \
  LLVM_PROFILE_FILE="$profile_file" \
  CARGO_TARGET_DIR="$pgo_root/instrumented" \
  dist build --artifacts=local --target="$target" "$@" \
  > "$pgo_run/instrumented-manifest.json"

binary="$pgo_root/instrumented/$target/dist/chronon"
training=("$python" scripts/train_release_pgo.py "$binary" "$pgo_run/training")
if [[ "$host" == *-apple-darwin ]]; then
  # Match the macOS test jobs: the Python target has get-task-allow, and root
  # can inspect it without adding restricted entitlements to the profiler.
  sudo -n env LLVM_PROFILE_FILE="$profile_file" NO_COLOR=1 "${training[@]}" >&2
else
  LLVM_PROFILE_FILE="$profile_file" NO_COLOR=1 "${training[@]}" >&2
fi

"$llvm_profdata" merge --failure-mode=any "$pgo_run/raw" -o "$pgo_run/merged.profdata"
"$llvm_profdata" show "$pgo_run/merged.profdata" > "$pgo_run/profile-summary.txt"
cat "$pgo_run/profile-summary.txt" >&2

RUSTFLAGS="${RUSTFLAGS:-} -Cprofile-use=$pgo_run/merged.profdata -Cllvm-args=-pgo-warn-missing-function" \
  dist build --artifacts=local --target="$target" "$@"

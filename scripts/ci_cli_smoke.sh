#!/usr/bin/env bash

set -euo pipefail

MODE="${1:?usage: ci_cli_smoke.sh <direct|coverage> <python> [python-3.15]}"
PYTHON="${2:?missing primary Python executable}"
PYTHON315="${3:-}"

case "$MODE" in
  direct)
    CHRONON_BIN="${CHRONON_BIN:-./target/debug/chronon}"
    chronon() { "$CHRONON_BIN" "$@"; }
    ;;
  coverage)
    chronon() { cargo llvm-cov run --locked --no-report --bin chronon -- "$@"; }
    ;;
  *)
    echo "unknown smoke mode: $MODE" >&2
    exit 2
    ;;
esac

assert_surface() {
  local command="$1"
  local expected="$2"
  local actual
  actual="$(chronon "$command" --help 2>&1 \
    | sed -nE 's/^[[:space:]]+(-[a-zA-Z], )?(--[a-z][a-z-]*).*/\2/p' \
    | sort -u)"
  if ! diff -u <(printf '%s\n' "$expected" | sed '/^$/d' | sort -u) <(printf '%s\n' "$actual"); then
    echo "CLI option coverage manifest is stale for '$command'" >&2
    exit 1
  fi
}

# Keep this manifest exhaustive. The smoke calls below exercise the options whose
# behavior is cheap and deterministic; the control/subprocess lifecycle ceremonies
# and parser rejection cases are covered by tests/cli/commands.rs and src/cli/mod.rs.
assert_surface dump "
--blocking
--core
--help
--json
--lib-method
--locals
--native
--native-all-threads
--native-max-frames
--native-only
--native-stack-size
--native-symbols
--no-cache
--no-gc
--no-source
--opcodes
--pid
--show-importlib
--show-python-runtime
--source-context
--subprocesses
--syscalls
--version
--with-gsym"

OTEL_CONTEXT_OPTION=""
if [[ "$(uname -m)" =~ ^(x86_64|aarch64)$ ]]; then
  OTEL_CONTEXT_OPTION="--otel-context"
fi

assert_surface run "
--binary-compression
--blocking
--control
--control-mode
--duration
--format
--full-filenames
--gecko-skip-idle
--help
--label
--label-from-env
--kernel
--merge
--merge-downsample
--mode
--native
--native-all-threads
--native-max-frames
--native-only
--native-stack-size
--native-symbols
--no-cache
--no-gc
--opcodes
$OTEL_CONTEXT_OPTION
--output
--perf
--pid
--poll-interval
--pyroscope-base-url
--pyroscope-basic-auth
--pyroscope-bearer-token
--pyroscope-header
--pyroscope-label
--pyroscope-label-from-env
--pyroscope-max-retries
--pyroscope-queue-size
--pyroscope-service-name
--pyroscope-tenant-id
--pyroscope-upload-interval
--pyroscope-upload-timeout
--quiet
--rate
--show-importlib
--show-python-runtime
--show-stats
--startup-timeout
--stats-format
--subinterpreters
--subprocesses
--syscalls
--version
--with-gsym"

assert_surface replay "
--binary-compression
--format
--full-filenames
--help
--hide-importlib
--merge
--merge-downsample
--opcodes
--output
--version"

TMPDIR="$(mktemp -d /tmp/chronon-cli-smoke.XXXXXX)"
PID=""
PID315=""
cleanup() {
  if [[ -n "$PID" ]]; then kill "$PID" 2>/dev/null || true; fi
  if [[ -n "$PID315" ]]; then kill "$PID315" 2>/dev/null || true; fi
  rm -rf "$TMPDIR"
}
trap cleanup EXIT

wait_until_ready() {
  local output="$1"
  local errors="$2"
  for _ in {1..100}; do
    grep -q '^ready$' "$output" && return 0
    sleep 0.05
  done
  cat "$errors" >&2
  return 1
}

require_output() {
  local path="$1"
  [[ -s "$path" ]] || {
    echo "expected non-empty output: $path" >&2
    return 1
  }
}

"$PYTHON" scripts/ci_test_target.py >"$TMPDIR/target.out" 2>"$TMPDIR/target.err" &
PID=$!
wait_until_ready "$TMPDIR/target.out" "$TMPDIR/target.err"

# dump: positional and flagged targets, display modes, cache/import handling,
# hybrid/native-only tuning, subprocess traversal, and every core discovery mode.
chronon dump "$PID" >"$TMPDIR/dump-positional.txt"
chronon dump --pid "$PID" --source-context 1 --locals=normal --opcodes \
  --no-cache --show-importlib >"$TMPDIR/dump-display.txt"
chronon dump --pid "$PID" --blocking --native --locals=verbose \
  --no-source --no-gc >"$TMPDIR/dump-compact.txt"
chronon dump --pid "$PID" --native-only --native-stack-size 1048576 \
  --native-max-frames 128 --native-all-threads --native-symbols functions \
  >"$TMPDIR/dump-native.txt"
chronon dump --pid "$PID" --subprocesses >"$TMPDIR/dump-subprocesses.txt"
chronon dump --pid "$PID" --json --native --locals --subprocesses |
  "$PYTHON" -c 'import json, sys; assert json.load(sys.stdin)["pid"] == int(sys.argv[1])' "$PID"

CORE_FILE="$TMPDIR/core.$PID"
gcore -o "$TMPDIR/core" "$PID" >"$TMPDIR/gcore.out" 2>"$TMPDIR/gcore.err"
chronon dump --core "$CORE_FILE" --lib-method auto >"$TMPDIR/core-auto.txt"
for lib_method in rendezvous nt-file; do
  chronon dump --core "$CORE_FILE" --native --lib-method "$lib_method" \
    >"$TMPDIR/core-$lib_method.txt"
done
chronon dump --core "$CORE_FILE" --native --no-source --no-gc \
  --lib-method auto >"$TMPDIR/core-native.txt"
chronon dump --core "$CORE_FILE" --json | "$PYTHON" -c 'import json, sys; json.load(sys.stdin)'

# run: all modes/rate spellings, every output collector, native tuning,
# statistics, quiet mode, control setup, subprocess merge, and both startup paths.
for profile_mode in wall cpu gil all; do
  chronon run --pid "$PID" -d 250ms --mode "$profile_mode" \
    -o "$TMPDIR/mode-$profile_mode.svg"
done
for rate in 100 1k max; do
  chronon run --pid "$PID" -d 250ms --rate "$rate" -o "$TMPDIR/rate-$rate.svg"
done

chronon run --pid "$PID" -d 250ms -f flamegraph --full-filenames \
  -o "$TMPDIR/profile.svg"
chronon run --pid "$PID" -d 250ms -f gecko --gecko-skip-idle \
  -o "$TMPDIR/profile.gecko.json"
chronon run --pid "$PID" -d 250ms -f speedscope -o "$TMPDIR/profile.speedscope.json"
chronon run --pid "$PID" -d 250ms -f chrometrace -o "$TMPDIR/profile.trace.json"
chronon run --pid "$PID" -d 250ms -f stackcollapse --opcodes --subinterpreters \
  -o "$TMPDIR/profile.folded"
chronon run --pid "$PID" -d 250ms -f pprof -o "$TMPDIR/profile.pb.gz"
chronon run --pid "$PID" -d 250ms -f binary --binary-compression true \
  -o "$TMPDIR/profile.bin"
chronon run --pid "$PID" -d 250ms -f binary --binary-compression false \
  -o "$TMPDIR/profile-uncompressed.bin"

chronon run --pid "$PID" -d 250ms --native --show-python-runtime \
  --native-stack-size 1048576 --native-max-frames 128 --native-all-threads \
  --native-symbols dynsym \
  -o "$TMPDIR/profile-native.svg"
chronon run --pid "$PID" -d 250ms --native-only --native-stack-size 1048576 \
  --native-max-frames 128 -o "$TMPDIR/profile-native-only.svg"
chronon run --pid "$PID" -d 250ms --blocking --native --no-gc --no-cache \
  --show-importlib -o "$TMPDIR/profile-capture-options.svg"
chronon run --pid "$PID" -d 250ms --show-stats --stats-format json \
  -o "$TMPDIR/profile-stats.svg" 2>"$TMPDIR/stats.json"
chronon run --pid "$PID" -d 250ms --quiet -o "$TMPDIR/profile-quiet.svg"
chronon run --pid "$PID" -d 250ms --control "fifo:$TMPDIR/control.fifo" \
  -o "$TMPDIR/profile-control.svg"
chronon run --pid "$PID" -d 250ms --subprocesses --merge --merge-downsample 2 \
  --poll-interval 100ms -f gecko -o "$TMPDIR/profile-merged.gecko.json"

chronon run -d 1s --startup-timeout 2s \
  -o "$TMPDIR/spawn-python.svg" -- "$PYTHON" scripts/ci_short_sleep.py
chronon run -d 1s --startup-timeout 2s --native \
  -o "$TMPDIR/spawn-native.svg" -- "$PYTHON" scripts/ci_short_sleep.py

# replay: all replay collectors plus filename/opcode/import filtering and merge.
chronon replay "$TMPDIR/profile.bin" -f binary --binary-compression true \
  -o "$TMPDIR/replay.bin"
chronon replay "$TMPDIR/profile.bin" -f flamegraph --full-filenames \
  -o "$TMPDIR/replay.svg"
chronon replay "$TMPDIR/profile.bin" -f gecko -o "$TMPDIR/replay.gecko.json"
chronon replay "$TMPDIR/profile.bin" -f speedscope -o "$TMPDIR/replay.speedscope.json"
chronon replay "$TMPDIR/profile.bin" -f chrometrace -o "$TMPDIR/replay.trace.json"
chronon replay "$TMPDIR/profile.bin" -f stackcollapse --opcodes --hide-importlib \
  -o "$TMPDIR/replay.folded"
chronon replay "$TMPDIR/profile.bin" -f pprof -o "$TMPDIR/replay.pb.gz"
cp "$TMPDIR/profile.bin" "$TMPDIR/profile-copy.bin"
chronon replay "$TMPDIR/profile.bin" "$TMPDIR/profile-copy.bin" --merge \
  --merge-downsample 2 -f gecko -o "$TMPDIR/replay-merged.gecko.json"

# Python 3.15-only exception sampling.
if [[ -n "$PYTHON315" && -x "$PYTHON315" ]]; then
  "$PYTHON315" scripts/ci_test_target.py >"$TMPDIR/target315.out" \
    2>"$TMPDIR/target315.err" &
  PID315=$!
  wait_until_ready "$TMPDIR/target315.out" "$TMPDIR/target315.err"
  chronon run --pid "$PID315" -d 250ms --mode exception \
    -o "$TMPDIR/profile-exception.svg"
fi

for output in \
  "$TMPDIR/dump-positional.txt" \
  "$TMPDIR/dump-display.txt" \
  "$TMPDIR/dump-native.txt" \
  "$TMPDIR/core-auto.txt" \
  "$TMPDIR/core-native.txt" \
  "$TMPDIR/profile.svg" \
  "$TMPDIR/profile.bin" \
  "$TMPDIR/profile-uncompressed.bin" \
  "$TMPDIR/profile.trace.json" \
  "$TMPDIR/profile.folded" \
  "$TMPDIR/profile.pb.gz" \
  "$TMPDIR/replay.svg" \
  "$TMPDIR/replay.pb.gz" \
  "$TMPDIR/replay-merged.gecko.json"; do
  require_output "$output"
done

echo "CLI smoke matrix passed in $MODE mode"

#!/usr/bin/env bash

set -euo pipefail

python="${1:?usage: ci_wheel_smoke.sh <python> [wheel-directory]}"
wheel_dir="${2:-$GITHUB_WORKSPACE/dist}"
venv="$RUNNER_TEMP/chronon-wheel-venv"

mkdir -p "$wheel_dir"
"$python" --version
uvx --from 'maturin>=1.9.4,<2' maturin build \
  --locked \
  --release \
  --interpreter "$python" \
  --out "$wheel_dir"

set -- "$wheel_dir"/*.whl
if [[ $# -ne 1 || ! -f "$1" ]]; then
  printf 'expected exactly one wheel in %s\n' "$wheel_dir" >&2
  exit 1
fi
wheel=$1

venv_python="$python"
if [[ "${OSTYPE:-}" == linux* && "$(uname -m)" == x86_64 ]] && \
  "$python" -c 'import sys; raise SystemExit(sys.version_info[:2] != (3, 13))'
then
  uv python install 3.13
  venv_python="$(uv python find --managed-python 3.13)"
fi

uv venv --clear --python "$venv_python" "$venv"
if [[ "${OSTYPE:-}" == darwin* ]]; then
  scripts/codesign_macos_python.sh "$venv/bin/python"
fi
uv pip install --python "$venv/bin/python" \
  "$wheel" \
  'pytest==9.1.1' \
  'ipython==9.16.0'

cd "$RUNNER_TEMP"
"$venv/bin/python" - <<'PY'
from importlib import import_module
from importlib.metadata import version
from pathlib import Path

import chronon

native = import_module("chronon._native")
assert version("chronon") == chronon.__version__
assert "site-packages" in Path(chronon.__file__).parts
assert "site-packages" in Path(native.__file__).parts
assert callable(chronon.is_python_process)
print(f"installed chronon {chronon.__version__} from {chronon.__file__}")
PY

report="$RUNNER_TEMP/wheel-pytest.xml"
expected_skips=0
if [[ "${OSTYPE:-}" == darwin* ]]; then
  # Linux-only tests cover ptrace permissions, non-UTF-8 paths, and /proc names.
  expected_skips=3
fi
privileged_path="$PATH"
if command -v rustc >/dev/null; then
  rust_sysroot="$(rustc --print sysroot)"
  privileged_path="$rust_sysroot/bin:$privileged_path"
fi

set +e
sudo -n env "PATH=$privileged_path" "$venv/bin/python" -m pytest \
  -p no:cacheprovider \
  --import-mode=importlib \
  --junitxml="$report" \
  "$GITHUB_WORKSPACE/python/tests" \
  -v -ra
test_status=$?
set -e

test_outcome=failure
if [[ "$test_status" -eq 0 ]]; then
  test_outcome=success
fi

set +e
sudo -n env \
  "GITHUB_STEP_SUMMARY=${GITHUB_STEP_SUMMARY:-}" \
  "TEST_OUTCOME=$test_outcome" \
  "EXPECTED_SKIPS=$expected_skips" \
  "$venv/bin/python" "$GITHUB_WORKSPACE/scripts/ci_junit_summary.py" \
  "$report" "Installed wheel pytest"
summary_status=$?
set -e

if [[ "$test_status" -ne 0 ]]; then
  exit "$test_status"
fi
exit "$summary_status"

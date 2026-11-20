# Contributing to Chronon

Bug fixes and documentation fixes can go straight to a pull request. For a new
feature or a large change, open an issue first so the design is agreed before
you write the code.

Everyone taking part is expected to follow the
[code of conduct](CODE_OF_CONDUCT.md). Report security problems as described in
the [security policy](SECURITY.md).

## Setup

You need:

- A stable Rust toolchain and a C compiler.
- CPython 3.13 or newer with its development headers, for the tests and the
  Python extension.
- [uv](https://docs.astral.sh/uv/) for the Python package and the docs.
- [cargo-nextest](https://nexte.st/) to run the tests the way CI does.

Build with `make build`. `make help` lists the main targets.

## Tests

The integration tests start Python processes and profile them. Set
`CHRONON_TEST_PYTHON` to the interpreter they should use:

```bash
export CHRONON_TEST_PYTHON="$(command -v python3.13)"
make test          # cargo test
make test-nextest  # what CI runs
make test-unit     # library unit tests only
```

On Linux the CLI tests attach to processes that are not children of `chronon`,
so set `kernel.yama.ptrace_scope` to 0 as CI does
(`sudo sysctl -w kernel.yama.ptrace_scope=0`) or run the tests as root. On
macOS `make test` runs under `sudo`; to run a locally built binary without it,
sign it with `scripts/codesign_macos_debugger.sh target/debug/chronon`. See
[How to set up platform permissions](https://hudson-trading.github.io/chronon/guide/how-to/#how-to-set-up-platform-permissions).

## Before you open a pull request

Run `make ci`, the local equivalent of CI. `make fmt` and `make py-format` fix
formatting.

A pull request should make one change and explain what it does and why. A bug
fix needs a test that fails without it. If the change is visible to users, add
an entry under `[Unreleased]` in [CHANGELOG.md](CHANGELOG.md). If it adds code
adapted from another project, record the source and license in
[THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt).

Preview the docs in `docs/` with `uv sync --all-extras && uv run zensical serve`.

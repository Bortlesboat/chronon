<p align="center">
  <img src="https://raw.githubusercontent.com/hudson-trading/chronon/main/images/logo.png" alt="Chronon" width="400">
</p>

<h1 align="center">Chronon</h1>

<p align="center">
  An out-of-process sampling profiler for Python and native code on Linux and macOS.
</p>

<p align="center">
  <a href="https://github.com/hudson-trading/chronon/actions/workflows/test.yml?query=branch%3Amain+event%3Apush"><img src="https://img.shields.io/badge/dynamic/json?url=https%3A%2F%2Fapi.github.com%2Frepos%2Fhudson-trading%2Fchronon%2Factions%2Fworkflows%2Ftest.yml%2Fruns%3Fbranch%3Dmain%26event%3Dpush%26status%3Dcompleted%26per_page%3D1&amp;query=%24.workflow_runs%5B0%5D.conclusion&amp;label=tests" alt="Latest completed Test run on main"></a>
  <a href="https://github.com/hudson-trading/chronon/actions/workflows/docs-pages.yml?query=branch%3Amain"><img src="https://img.shields.io/github/actions/workflow/status/hudson-trading/chronon/docs-pages.yml?branch=main&amp;label=docs" alt="Documentation build"></a>
  <a href="https://github.com/hudson-trading/chronon/actions/workflows/release.yml?query=branch%3Amain"><img src="https://img.shields.io/github/actions/workflow/status/hudson-trading/chronon/release.yml?branch=main&amp;label=release" alt="Release workflow"></a>
  <a href="https://pypi.org/project/chronon-profiler/"><img src="https://img.shields.io/pypi/v/chronon-profiler?label=PyPI" alt="PyPI"></a>
  <a href="https://crates.io/crates/chronon-profiler"><img src="https://img.shields.io/crates/v/chronon-profiler" alt="crates.io"></a>
</p>

<p align="center">
  <a href="#installation">Installation</a> ·
  <a href="#supported-platforms">Supported platforms</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="https://hudson-trading.github.io/chronon/">Documentation</a> ·
  <a href="https://github.com/hudson-trading/chronon/releases/latest">Latest release</a> ·
  <a href="https://github.com/hudson-trading/chronon/blob/main/CHANGELOG.md">Changelog</a>
</p>

Chronon can start a program or attach to a process by PID. It reads Python and
native stacks without changes to your code. You can see Python, C, C++, and
Rust frames in the same flamegraph.

## Installation

For the **CLI and Python API**, install [`chronon-profiler` from PyPI](https://pypi.org/project/chronon-profiler/)
in your Python environment.

```bash
python3 -m pip install chronon-profiler
chronon --version
```

Use `import chronon` in Python. For Jupyter support, use
`python3 -m pip install "chronon-profiler[jupyter]"`.

For the **CLI only**, [download a binary](#supported-platforms) or install it
from [crates.io](https://crates.io/crates/chronon-profiler) with Cargo.

```bash
cargo install --locked chronon-profiler
```

To use the latest code on `main`, [build from source](#build-from-source).

## Supported platforms

Each download contains the standalone CLI. Choose the static Linux build for
Alpine Linux or systems with glibc older than 2.34.

| Platform | x86-64 | Arm64 | Python wheels |
|---|---|---|---|
| Linux, glibc 2.34 or later | [Download][gnu-x86] | [Download][gnu-arm] | Both architectures |
| Linux, static musl | [Download][musl-x86] | [Download][musl-arm] | None |
| macOS | No binary | [Download][mac-arm] | Apple Silicon |

[gnu-x86]: https://github.com/hudson-trading/chronon/releases/latest/download/chronon-profiler-x86_64-unknown-linux-gnu.tar.gz
[gnu-arm]: https://github.com/hudson-trading/chronon/releases/latest/download/chronon-profiler-aarch64-unknown-linux-gnu.tar.gz
[musl-x86]: https://github.com/hudson-trading/chronon/releases/latest/download/chronon-profiler-x86_64-unknown-linux-musl.tar.gz
[musl-arm]: https://github.com/hudson-trading/chronon/releases/latest/download/chronon-profiler-aarch64-unknown-linux-musl.tar.gz
[mac-arm]: https://github.com/hudson-trading/chronon/releases/latest/download/chronon-profiler-aarch64-apple-darwin.tar.gz

**Python wheels** support CPython 3.12 through 3.15 and free-threaded
CPython 3.14 and 3.15.

**Python stack capture** supports CPython 3.13 through 3.15, with or without
the GIL.
CPython 3.12 requires Chronon's debug-offset patch in the target interpreter.

Native-only profiles do not require Python. Only Linux supports `--perf`,
`--syscalls`, and core dump analysis.

<details>
<summary>Verify and install a standalone CLI archive</summary>

Download the corresponding `.sha256` file from the [latest release](https://github.com/hudson-trading/chronon/releases/latest).
In the download directory, check the archive for your platform.

On Linux, set `archive` to the name of your download. This example uses the
static x86-64 build.

```bash
archive=chronon-profiler-x86_64-unknown-linux-musl.tar.gz
sha256sum -c "$archive.sha256"
```

On macOS, use the Apple Silicon archive.

```bash
archive=chronon-profiler-aarch64-apple-darwin.tar.gz
sed '/^[[:space:]]*$/d' "$archive.sha256" | shasum -a 256 -c -
```

If the result is `OK`, install the CLI. Add its directory to your `PATH`.

```bash
tar -xzf "$archive"
mkdir -p "$HOME/.local/bin"
install -m 0755 "${archive%.tar.gz}/chronon" "$HOME/.local/bin/chronon"
export PATH="$HOME/.local/bin:$PATH"
chronon --version
```

</details>

## Quick start

Profile a Python program and open `profile.svg` in a browser to inspect the flamegraph.

```bash
chronon run -- python3 app.py
```

To profile an active process for 30 seconds, replace `12345` with its PID.

```bash
chronon run --pid 12345 --duration 30s
```

Use `--native` to include native frames in a Firefox Profiler trace.

```bash
chronon run --pid 12345 --native --format gecko -o profile.gecko.json
```

Use `dump` to inspect stacks, source code, and local variables.

```bash
chronon dump 12345 --locals
```

For a native application, use `--native-only`.

```bash
chronon run --native-only -- ./my-program --its-argument
```

To combine child processes in one profile, use `--merge`. This example also
records the target's `JOB_ID` environment variable as a label.

```bash
chronon run --subprocesses --merge -f binary --label-from-env JOB_ID -- python3 worker.py
```

### Perf mode (Linux)

Use `--perf` to record CPU samples through Linux perf events.

```bash
chronon run --perf -- python3 script.py
```

Perf mode adds kernel frames on top of Python and native stacks and samples CPU
time only. Add `--subprocesses` to include child processes in the same trace.
Spawned Python commands get `PYTHONPERFSUPPORT=1` automatically. In `--pid`
attach mode, Python frames resolve only if the target was already started with
`-X perf` or `PYTHONPERFSUPPORT=1`. Otherwise Chronon warns and still records
the perf stacks it can. If kernel stacks are unavailable, Chronon warns and
continues with user-space stacks only.

Pass `--kernel false` to exclude kernel frames. All output formats are supported.
Binary output also works with `chronon replay`.

See the [tutorial](https://hudson-trading.github.io/chronon/guide/tutorial/)
for a complete walkthrough.

## Commands and capabilities

`chronon run` supports wall-clock, CPU, GIL, thread-state, and exception modes.
Use a FIFO or Unix socket to pause or resume a session or take a snapshot.

| Command | Purpose | Notable capabilities |
|---|---|---|
| `chronon run` | Record a live process or launched command | Sampling modes and rates, native stacks, opcodes, syscalls, subprocesses, labels, runtime control, Pyroscope streaming, and multiple output formats |
| `chronon dump` | Print an immediate stack snapshot | Source context, locals, opcodes, native frames, syscalls, subprocess trees, and Linux core files |
| `chronon replay` | Convert or combine binary profiles | Format conversion, multi-profile merging, downsampling, opcode labels, and importlib filtering |

Run `chronon <command> --help` for the options accepted by the installed
version. The complete [CLI reference is published on GitHub
Pages](https://hudson-trading.github.io/chronon/guide/cli-reference/) and
documents every flag, default, interaction, and environment variable.

For profile analysis with an LLM agent, see the
[LLM Support guide](https://hudson-trading.github.io/chronon/guide/llm-support/).
It explains installation of `chronon-query` and its skill for Codex or Claude Code.

## Output formats

| Format | CLI value | Destination |
|---|---|---|
| Interactive flamegraph | `flamegraph` | Self-contained `.svg` file |
| Firefox Profiler | `gecko` | JSON for [Firefox Profiler](https://profiler.firefox.com/) |
| Speedscope | `speedscope` | JSON for [Speedscope](https://www.speedscope.app/) |
| Perfetto trace | `chrometrace` | Streaming protobuf for [Perfetto](https://ui.perfetto.dev/) |
| Collapsed stacks | `stackcollapse` | Folded text for the FlameGraph toolchain |
| pprof | `pprof` | Gzip-compressed protobuf for `go tool pprof` and compatible tools |
| Chronon binary | `binary` | Optionally compressed, replayable `.bin` recording |
| Grafana Pyroscope | `pyroscope` | Remote pprof stream. You can add one local format |

Binary recordings retain process identity, timestamps, Python version,
sampling interval, host, user, command line, and custom labels. Use
`chronon replay` to render them later or merge recordings from several
processes.

## Platform permissions

The OS must permit Chronon to inspect the target process.

On Linux, `chronon run -- ...` normally works for a same-user child under the parent-process ptrace policy.
Arbitrary PID attachment can need a lower Yama `ptrace_scope`, `CAP_SYS_PTRACE`, or root access.
Containers generally need `SYS_PTRACE` and a seccomp policy that permits the required syscalls.

`chronon run --perf` uses Linux perf events instead of ptrace and can require
`kernel.perf_event_paranoid=-1`, root, `CAP_PERFMON`, and enough
`kernel.perf_event_mlock_kb` for the requested stack size.

On macOS, live profiling uses `task_for_pid`. Run with appropriate privileges
or [sign a local build with the debugger entitlement](#build-from-source).

See the [permissions guide](https://hudson-trading.github.io/chronon/guide/how-to/#how-to-set-up-platform-permissions)
for commands and troubleshooting advice.

## Python API

The `chronon` Python package supports background capture, live streams, single-shot samples, and binary profile analysis.
It also supports self-profiling and IPython/Jupyter integration.

```python
import chronon

job = chronon.profile_process(
    pid=12345,
    output_path="profile.bin",
    duration_secs=10,
)
result = job.wait()
profile = chronon.read_profile(result.output_path)

for sample in profile:
    for frame in sample:
        print(frame.function, frame.file, frame.line)
```

Start with the [Python API guide](https://hudson-trading.github.io/chronon/python-api/)
and its [reference](https://hudson-trading.github.io/chronon/python-api/reference/).

## Release integrity

GitHub releases are immutable and include:

- SHA-256 files for each platform archive and the source archive.
- a combined `sha256.sum`.
- a cargo-dist release manifest.
- a CycloneDX software bill of materials.
- a GitHub release attestation.

After download, check the asset checksum locally. Maintainers and users
with a recent GitHub CLI that supports release verification can additionally
verify the release and asset attestations:

```bash
gh release verify v0.17.1 --repo hudson-trading/chronon
gh release verify-asset v0.17.1 chronon-profiler-aarch64-apple-darwin.tar.gz \
  --repo hudson-trading/chronon
```

## Development

### Build from source

Install a stable Rust toolchain and a C compiler. Then build the CLI.

```bash
git clone https://github.com/hudson-trading/chronon.git
cd chronon
cargo build --release --locked --bin chronon
```

On macOS, you can sign the binary with the debugger entitlement before installation.

```bash
scripts/codesign_macos_debugger.sh target/release/chronon
```

Install the CLI in a directory on your `PATH`.

```bash
sudo install -m 0755 target/release/chronon /usr/local/bin/chronon
```

To build the Python package from the same checkout, use [uv](https://docs.astral.sh/uv/).

```bash
uv sync --extra dev
uv run python -c "import chronon; print(chronon.__version__)"
uv run chronon --version
```

Use `uv run` for each command or activate the environment once.

```bash
source .venv/bin/activate
```

### Development commands

The Makefile exposes the common workflows:

```bash
make help
make build
make lint
make py-check
make py-test
make test
```

Some integration tests require the same ptrace or macOS task-port permissions
as normal profiling. See [CONTRIBUTING.md](CONTRIBUTING.md) for the development
setup, [RELEASE.md](RELEASE.md) for the maintainer release process and
[CHANGELOG.md](CHANGELOG.md) for user-visible changes.

## License

Chronon is licensed under the [MIT License](LICENSE).

Dependencies and adapted source retain their own licenses. See the
[third-party notices](THIRD_PARTY_NOTICES.txt) and the
[Licenses documentation](https://hudson-trading.github.io/chronon/licenses/).

<p align="center">
  <img src="images/logo.png" alt="Chronon" width="400">
</p>

# Chronon

**A high-performance, out-of-process sampling profiler for Python and native code.**

[![Test](https://github.com/hudson-trading/chronon/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/hudson-trading/chronon/actions/workflows/test.yml?query=branch%3Amain)
[![Docs](https://github.com/hudson-trading/chronon/actions/workflows/docs-pages.yml/badge.svg?branch=main)](https://github.com/hudson-trading/chronon/actions/workflows/docs-pages.yml?query=branch%3Amain)
[![Release](https://github.com/hudson-trading/chronon/actions/workflows/release.yml/badge.svg?branch=main)](https://github.com/hudson-trading/chronon/actions/workflows/release.yml?query=branch%3Amain)

[Documentation](https://hudson-trading.github.io/chronon/) ·
[Releases](https://github.com/hudson-trading/chronon/releases) ·
[Changelog](CHANGELOG.md) ·
[License](LICENSE)

Chronon attaches to an active process or launches a new one and reads its stacks
from the outside. It does not import an agent into the target or require changes
to the target program. Python-only, native-only, and merged Python plus
C/C++/Rust stacks are supported on Linux and macOS.

## Highlights

- Profile an active PID or launch a command under the profiler.
- Select wall-clock, CPU, GIL, full thread-state, or exception sampling.
- Capture hybrid Python/native stacks, native-only applications, Python
  opcodes, local variables, import activity, and Linux blocked syscalls.
- Follow subprocess trees, keep separate profiles, or merge them into one
  recording.
- Take live snapshots and pause, resume, or stop long sessions through a FIFO
  or Unix socket control channel.
- Write flamegraphs, Firefox Profiler, Speedscope, Perfetto traces,
  pprof profiles, collapsed stacks, or Chronon's replayable binary format.
- Stream the same samples to Grafana Pyroscope and retain one local format.
- Record capture metadata and custom labels that survive replay and merging.
- Automate capture and analysis through the Python API, such as streaming,
  self-profiling, and Jupyter support.

## Compatibility

Python stack profiling supports upstream CPython 3.13 through 3.15.
This includes free-threaded builds. CPython 3.12 is supported only when built with Chronon's
debug-offset patch. An ordinary upstream CPython 3.12 build cannot be profiled
for Python stacks. Native-only profiling does not require Python.

Prebuilt release archives are published for these targets:

| Operating system | Architecture | Release target |
|---|---|---|
| Linux, glibc 2.34 or newer | x86-64 | `x86_64-unknown-linux-gnu` |
| Linux, glibc 2.34 or newer | Arm64 | `aarch64-unknown-linux-gnu` |
| Linux, statically linked | x86-64 | `x86_64-unknown-linux-musl` |
| Linux, statically linked | Arm64 | `aarch64-unknown-linux-musl` |
| macOS | Apple Silicon (Arm64) | `aarch64-apple-darwin` |

There is no Intel macOS release archive. Linux core-dump analysis and
`--syscalls` are Linux-only.

## Installation

### Python package

Install the CLI and Python API in one package:

```bash
pip install chronon-profiler
chronon --version
```

For Jupyter support, install `chronon-profiler[jupyter]`.
The Python import remains `chronon`.
These commands require a published package in your package index.
For an unreleased checkout, use the [source build instructions](#build-from-source).

Wheels support CPython 3.12 through 3.15 on Linux x86-64 and Arm64 with glibc
2.34 or newer, and Apple Silicon macOS. Free-threaded 3.14 and 3.15 wheels are
also available. Source installation needs Rust and a C compiler.

### Cargo package

Install the CLI with Cargo:

```bash
cargo install chronon-profiler
chronon --version
```

### Prebuilt CLI

Open the [latest release](https://github.com/hudson-trading/chronon/releases/latest)
in GitHub and download the archive matching the table above. Each archive has
a SHA-256 file with it.

For example, on Apple Silicon macOS:

```bash
archive=chronon-profiler-aarch64-apple-darwin.tar.gz
sed '/^[[:space:]]*$/d' "$archive.sha256" | shasum -a 256 -c -
tar -xzf "$archive"
sudo install -m 0755 "${archive%.tar.gz}/chronon" /usr/local/bin/chronon
chronon --version
```

The `*-linux-musl` archives are fully static and are the most portable Linux
option. The `*-linux-gnu` archives require glibc 2.34 or newer.

### Build from source

A stable Rust toolchain and a C compiler are required.

```bash
git clone https://github.com/hudson-trading/chronon.git
cd chronon
cargo build --release --locked --bin chronon
sudo install -m 0755 target/release/chronon /usr/local/bin/chronon
```

On macOS, a local build can be ad-hoc signed with the debugger entitlement:

```bash
scripts/codesign_macos_debugger.sh target/release/chronon
```

To build the Python package from the repository, install [uv](https://docs.astral.sh/uv/) and run:

```bash
uv sync --extra dev
uv run python -c "import chronon; print(chronon.__version__)"
uv run chronon --version
```

Use `uv run` for commands from this checkout, or activate `.venv` first:

```bash
source .venv/bin/activate
```

## Quick start

Launch and profile a Python program to create `profile.svg`:

```bash
chronon run -- python3 app.py
```

Attach to an existing process for 30 seconds:

```bash
chronon run --pid 12345 --duration 30s
```

Capture hybrid Python and native frames in Firefox Profiler format:

```bash
chronon run --pid 12345 --native --format gecko -o profile.gecko.json
```

Inspect stacks, source, and local values immediately:

```bash
chronon dump 12345 --locals
```

Profile a native application without Python detection:

```bash
chronon run --native-only -- ./my-program --its-argument
```

### Perf mode (Linux)

Record through the kernel's perf events instead of Chronon's own sampler:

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

Profile and merge a subprocess tree with a label from the target's environment:

```bash
chronon run --subprocesses --merge --label-from-env JOB_ID -- python3 worker.py
```

See the [tutorial](https://hudson-trading.github.io/chronon/guide/tutorial/)
for a complete walkthrough.

## Commands and capabilities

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
or sign a source build with the debugger entitlement as shown above. The
prebuilt macOS release target is Apple Silicon (`aarch64`) only.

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

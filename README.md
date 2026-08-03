<p align="center">
  <img src="images/logo.png" alt="Chronon Logo" width="400">
</p>

# Chronon

**A high-performance remote profiler for Python applications**

Chronon is a sampling profiler written in Rust that profiles running processes from the outside—without injecting any code into them. It reads process memory directly to collect stack traces from Python processes, and can also profile native (C/C++/Rust) binaries using DWARF unwinding, enabling real-time profiling with minimal impact on your application.

## Features

Chronon provides zero-instrumentation profiling that lets you attach to any running Python process without modifying it. Generate interactive SVG flamegraphs showing where your application spends time, with the option to capture hybrid stack traces that include both Python and native (C/C++/Rust) frames in unified traces.

The profiler supports multiple profiling modes to match your investigation needs: wall-clock, CPU-only, GIL-only, active thread sampling, or exception-only mode (Python 3.15). Beyond live profiling, Chronon can analyze core dumps for post-mortem debugging of crashed processes. The tool works across Python 3.12, 3.13, 3.14, and 3.15, including free-threaded builds. Multiple output formats are supported: interactive SVG flamegraphs, Firefox Profiler JSON, Speedscope JSON, Chrome Trace Event JSON for Perfetto, collapsed-stack text for the FlameGraph toolchain, and a compact binary format for post-processing.

## Installation

```bash
cargo build --release
```

The binary will be available at `target/release/chronon`.

On macOS, attaching to another live process via `task_for_pid` requires either
running as root or a binary signed with the debugger entitlement. For a local
development build, you can ad-hoc sign `chronon` like this:

```bash
./scripts/codesign_macos_debugger.sh
./scripts/codesign_macos_debugger.sh ./target/debug/chronon
```

## Build Capabilities

Native stack unwinding and binary compression are always available. Binary compression is
enabled by default and can be disabled per recording with `--binary-compression=false`.
On Linux, debuginfod support activates when `DEBUGINFOD_URLS` is set.

```bash
cargo build --release
```

## Quick Start

### Generate a Flamegraph

Profile a running Python process:

```bash
chronon run --pid <PID> --duration 30 --output profile.svg
```

Or run and profile a process directly:

```bash
chronon run -- python3 script.py
chronon run -- python3 -m mymodule arg1 arg2
chronon run --native-only -- /usr/bin/myapp arg1 arg2
```

Open `profile.svg` in your browser for an interactive visualization.

### Dump Current Stack Traces

Get an instant snapshot of what all threads are doing:

```bash
chronon dump <PID>
```

### Analyze a Core Dump

Debug a crashed Python process:

```bash
chronon dump --core /path/to/core
```

## Profiling Modes

Chronon supports different sampling strategies depending on what you're investigating:

| Mode | Description | Best For |
|------|-------------|----------|
| `wall` | Sample all threads regardless of state | I/O-bound applications, latency analysis |
| `cpu` | Sample only threads on CPU | CPU-bound workloads |
| `gil` | Sample only the GIL-holding thread | Understanding GIL contention |
| `all` | Full thread state tracking | Comprehensive analysis |
| `exception` | Sample only threads with active exceptions | Exception debugging (Python 3.15) |

```bash
chronon run --pid <PID> --mode cpu --duration 60
```

## Output Formats

Chronon supports multiple output formats for different visualization tools:

| Format | Extension | Description |
|--------|-----------|-------------|
| `flamegraph` | `.svg` | Interactive SVG flamegraph (default) |
| `binary` | `.bin` | Compact binary format for post-processing |
| `gecko` | `.gecko.json` | Firefox Profiler format (https://profiler.firefox.com/) |
| `speedscope` | `.speedscope.json` | Speedscope format (https://www.speedscope.app/) |
| `chrometrace` | `.chrometrace.json` | Chrome Trace Event format for Perfetto (https://ui.perfetto.dev/) |
| `stackcollapse` | `.folded` | Collapsed-stack text format for the FlameGraph toolchain |

```bash
chronon run --pid <PID> --format gecko --output profile.gecko.json
```

## Native Stack Unwinding

Capture the complete picture with hybrid Python + native traces:

```bash
chronon run --pid <PID> --native
```

This shows you exactly where time is spent in C extensions, the Python runtime itself, and your Python code—all in one unified flamegraph.

## How It Works

Chronon operates entirely outside the target process using OS-level debugging APIs (`ptrace` on Linux, Mach APIs on macOS). The key challenge in remote Python profiling is that Python's internal data structures change between versions—field offsets shift, new fields appear, and memory layouts evolve. A naive approach would require hardcoding structure layouts for every Python version, creating a maintenance nightmare.

Chronon solves this through Python's embedded debug offsets. Starting with Python 3.12, the interpreter embeds a `_Py_DebugOffsets` structure that describes the memory layout of its own internal types: where to find the thread list in the runtime, where frames store their code objects, where code objects store function names. Chronon reads this metadata once at startup, then uses it to navigate Python's internals without version-specific knowledge. This single discovery step enables support for past and future Python versions with the same code path.

The profiling process follows Python's own internal structure. Chronon first locates the `_PyRuntime` global by scanning the process's memory maps and symbol tables. From there, it traverses the interpreter's linked list of thread states. Each thread maintains a chain of `_PyInterpreterFrame` structures representing the call stack. For each frame, Chronon reads the associated code object to extract the function name, filename, and line number table, then decodes the current instruction pointer to determine the exact source location.

When native stack unwinding is enabled, Chronon captures both the C-level call stack and the Python frame chain, then merges them into a unified trace. The profiler identifies where the Python interpreter's evaluation loop appears in the native stack and replaces those frames with the corresponding Python frames, preserving other native frames from C extensions, system libraries, and the Python runtime itself. The result is a complete picture showing the full path from `main()` through native code into Python and back.

This out-of-process approach means no code injection, no agents to install, and no process restarts. The same memory-reading mechanism works on live processes and core dumps alike, enabling both real-time profiling and post-mortem debugging with identical tooling.

## Crate Architecture

Chronon is organized as a Rust workspace with focused crates:

```
chronon/
├── chronon-process/        # Process memory abstraction
├── chronon-suspend/        # Thread suspension primitives
├── chronon-unwind/         # Frame-pointer and DWARF unwinding
├── chronon-python-engine/  # Python frame walking and local variable inspection
├── chronon-native-engine/  # Native stack unwinding and symbol resolution
├── chronon-formats/        # Local output serializers and the Pyroscope exporter
├── chronon/                # CLI and high-level API
└── chronon-py/             # Python bindings
```

## CLI Reference

### run

Profile a process and generate output.

```
chronon run [OPTIONS] [-- COMMAND...]
chronon run --pid <PID> [OPTIONS]

Options:
  -p, --pid <PID>             Attach to running process
  -o, --output <FILE>         Output file (default profile.<ext> based on --format: .svg/.bin/.gecko.json/.speedscope.json/.chrometrace.json/.folded)
  -f, --format <FORMAT>       Output format: flamegraph|binary|gecko|speedscope|chrometrace|stackcollapse|pyroscope [default: flamegraph]
  -d, --duration <SECONDS>    Profiling duration (0 = until exit or Ctrl-C) [default: 0]
  -r, --rate <RATE>           Sample rate per captured thread (e.g., 100, 1k, 10k, 0 = max) [default: 100]
      --mode <MODE>           Sampling mode: wall|cpu|gil|all|exception [default: wall]
      --native                Include native stack frames (hybrid Python + C)
      --native-only           Profile as native-only (skip Python detection entirely)
      --native-all-threads    Sample all OS threads, not just Python ones (requires --native)
      --native-stack-size <BYTES>     Maximum native stack capture size in bytes
      --native-max-frames <FRAMES>    Maximum native frames to unwind before truncating
      --show-python-runtime   Show Python runtime frames (libpython internals) in native mode
      --opcodes               Insert synthetic per-frame opcode frames into the captured stacks
      --syscalls              Add blocked Linux syscalls as synthetic leaf frames
      --no-gc                 Exclude garbage collection frames
      --blocking              Suspend threads during sampling
      --full-filenames        Show full file paths instead of basenames in output
      --gecko-skip-idle       Skip idle threads in Gecko output
      --binary-compression <BOOL>     Compress binary output with zstd [default: true]
      --subprocesses          Track subprocesses recursively (one output per child)
      --poll-interval <MS>    Subprocess discovery polling interval [default: 500]
      --startup-timeout <MS>  Startup probe timeout after initial traced attach [default: 500]
      --control <SPEC>        Runtime control channel: fifo:<path> or unix:<path>
      --show-stats            Print unwinder and failed-sample statistics after profiling
      --stats-format <FORMAT> Stats output format: text|json [default: text]
  -q, --quiet                 Suppress all output except warnings and errors
```

Repeat `--format` to write one local profile while also streaming the same
samples to Pyroscope, for example `-f flamegraph -f pyroscope`.

Examples:
```bash
chronon run --pid 1234                                # Attach to running Python process
chronon run -- python3 script.py                      # Run and profile a Python script
chronon run -- python3 -m mymodule arg1 arg2          # Run a Python module
chronon run --native -- python3 script.py --arg       # Hybrid Python + native traces
chronon run --native-only -- /usr/bin/myapp            # Profile a native binary
chronon run --pid 1234 -f gecko -o out.gecko.json     # Firefox Profiler format
chronon run --pid 1234 --syscalls -f gecko -o blocked.gecko.json
```

Runtime control examples:
```bash
# FIFO (fire-and-forget)
chronon run --control fifo:/tmp/chronon-ctl -- python3 app.py
echo snapshot > /tmp/chronon-ctl
echo stop > /tmp/chronon-ctl

# Unix socket (request/response; sender can block on reply)
chronon run --control unix:/tmp/chronon.sock -- python3 app.py
printf 'snapshot\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
# => ok snapshot /tmp/profile.001.svg
printf 'stop\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
# => ok stop
```

### dump

Single-shot stack dump with source code.

```
chronon dump <PID> [OPTIONS]
chronon dump --pid <PID> [OPTIONS]
chronon dump --core <FILE> [OPTIONS]

Options:
  -p, --pid <PID>             Process ID to dump
  -c, --core <FILE>           Core file to analyze
      --lib-method <METHOD>   Core file lib discovery: auto|rendezvous|nt-file [default: auto]
      --native                Include native stack frames
      --native-only           Dump native-only stacks (skip Python detection)
      --native-all-threads    Sample all OS threads, not just Python ones (requires --native or --native-only)
      --native-stack-size <BYTES>     Maximum native stack capture size in bytes
      --native-max-frames <FRAMES>    Maximum native frames to unwind before truncating
      --locals                Show local variables and arguments for each frame
      --syscalls              Show blocking Linux syscalls and resolved resources
      --show-python-runtime   Show Python runtime frames in native mode
      --no-gc                 Exclude garbage collection frames
      --no-source             Don't display source code context
      --blocking              Suspend threads during sampling
```

### replay

Replay a binary profile into different output formats.

```
chronon replay <INPUT> [OPTIONS]

Options:
  -f, --format <FORMAT>     Output format: flamegraph|binary|gecko|speedscope|chrometrace|stackcollapse [default: flamegraph]
  -o, --output <FILE>       Output file path (default depends on format)
      --opcodes             Insert synthetic per-frame opcode frames into the replayed output
      --full-filenames      Show full file paths instead of basenames in output
      --merge               Merge multiple profiles into one output
      --merge-downsample N  Keep every Nth logical sample per process while merging
```

Examples:
```bash
chronon replay profile.bin                              # flamegraph SVG
chronon replay profile.bin -f speedscope -o out.json    # speedscope JSON
chronon replay profile.*.bin --merge -f binary -o merged.bin
```

### benchmark

Benchmark sampling performance.

```
chronon benchmark <PID> [OPTIONS]

Options:
  -d, --duration <SECONDS>  Benchmark duration [default: 10]
      --threads <MODE>      Thread selection: all|main|active [default: all]
      --no-cache            Disable caching (for comparison)
      --native              Include native stack frames
      --blocking            Suspend threads during sampling
      --show-stats          Show detailed error statistics
```

## Platform Support

| Platform | Status |
|----------|--------|
| Linux x86_64 | Fully supported |
| Linux aarch64 | Fully supported |
| macOS x86_64 | Fully supported |
| macOS aarch64 (Apple Silicon) | Fully supported |

## Python Version Support

| Version | Standard | Free-threaded |
|---------|----------|---------------|
| 3.12 | Yes | — |
| 3.13 | Yes | Yes |
| 3.14 | Yes | Yes |
| 3.15 | Yes | Yes |

Chronon parses each supported Python debug-offset layout explicitly. Newer versions are rejected until their layout has been validated and added.

## Requirements

Chronon requires root privileges or `CAP_SYS_PTRACE` capability on Linux. On macOS, you need task port access, which may require SIP configuration. Python built with debug symbols provides the best results, though they are not strictly required.

## Debugging

Enable verbose logging:

```bash
RUST_LOG=trace chronon run --pid <PID>
```

## License

MIT

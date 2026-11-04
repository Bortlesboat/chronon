# CLI Reference

Complete command and option reference for Chronon. For a task-first
walkthrough, start with [Tutorial](tutorial.md). For mode
selection guidance, see [Concepts: Profiling modes](concepts.md#profiling-modes-and-thread-state).


## Commands

Chronon provides three subcommands:

| Command | Purpose |
|---------|---------|
| `run` | Profile a process and generate output |
| `dump` | Single-shot stack dump with source context |
| `replay` | Convert a binary profile to another output format |


---


## `chronon run`

Profile a process by attaching to a running PID or by launching a command.

```
chronon run [OPTIONS] [-- COMMAND...]
chronon run --pid <PID> [OPTIONS]
```

### Target selection

One of these is required:

| Option | Description |
|--------|-------------|
| `--pid <PID>`, `-p <PID>` | Attach to a running process by PID |
| `-- COMMAND...` | Launch a command and profile it |

Chronon is flexible, but still insists you pick an actual target.


### Sampling options

For practical guidance on choosing `wall`, `cpu`, `gil`, `all`, and
`exception`, see [Concepts: Profiling modes](concepts.md#profiling-modes-and-thread-state).

| Option | Default | Description |
|--------|---------|-------------|
| `--rate <RATE>`, `-r <RATE>` | `100` | Sample rate per captured thread. Values: `100`, `1k`, `10k`, `100k`, `1m`, decimals like `12.3k`, or `0`/`max` for maximum |
| `--duration <DURATION>`, `-d <DURATION>` | `0` | Profiling duration. Accepts unit suffixes: `30`, `30s`, `1.5m`, `250ms`, `2h`. Bare numbers are seconds. `0` means until exit or Ctrl+C |
| `--mode <MODE>` | `wall` | Sampling mode: `wall`, `cpu`, `gil`, `all`, `exception` |
| `--blocking` | off | Suspend threads during each sample for consistent snapshots |
| `--syscalls` | off | On Linux, add the current blocked syscall as a synthetic leaf frame, resolving resources and paths when possible |

!!! warning "High rate with `--blocking` can slow the target"

    Blocking mode pauses threads each sample. At very high rates, pause time
    can dominate runtime. Start with `--rate 1k` and adjust upward only if needed.

`--syscalls` takes a best-effort snapshot from `/proc/<pid>/task/<tid>/syscall`
immediately after each stack capture. File descriptors are resolved through
the sampled task's `/proc/<tid>/fd`, and pathname pointers are read from
`/proc/<pid>/mem` when permitted. These lookups are not atomic with the syscall
snapshot, so a target that concurrently replaces a descriptor or pathname may
race the displayed resource.
If arguments cannot be decoded, the syscall name still becomes the deepest leaf
beneath the captured stack. It appears there in Firefox Profiler and as the top
band in a conventional root-at-bottom flamegraph.
This assumes the target and Chronon use the same Linux syscall ABI. The flag
conflicts with `--gecko-skip-idle`, which would discard the blocked samples the
feature is intended to expose.


### Stack options

For hybrid Python + native stack behavior and trade-offs, see
[How-To: Hybrid stacks](how-to.md#how-to-capture-hybrid-python-native-stacks).

| Option | Default | Description |
|--------|---------|-------------|
| `--native` | off | Capture hybrid Python + native (C/C++/Rust) stacks |
| `--native-only` | off | Profile as a native binary, skip Python detection |
| `--subinterpreters` | off | Include all Python interpreters; by default only the main interpreter is sampled |
| `--native-all-threads` | off | Sample all OS threads, not just Python ones (requires `--native`) |
| `--native-symbols <LEVEL>` | `full` | Native symbol detail: `dynsym` reads only exported ELF dynamic symbols without debug files, `functions` resolves all available function names without DWARF, and `full` adds source lines and inline frames; unresolved frames use module+offset |
| `--with-gsym` | off | Linux only. Generate missing GSYM files in the background and imply `--native-symbols full`; existing GSYM files are read without this option |
| `--native-stack-size <BYTES>` | engine default | Maximum native stack capture size in bytes (requires `--native`, `--native-only`, or `--perf`; perf mode caps the value at 65528) |
| `--native-max-frames <FRAMES>` | engine default | Maximum native frames to unwind before truncating (requires `--native` or `--native-only`) |
| `--show-python-runtime` | off | Show Python runtime frames (libpython internals) in native and perf modes |
| `--no-gc` | off | Exclude garbage collection frames |
| `--opcodes` | off | Insert synthetic per-frame opcode markers into the captured stacks (works best with `--format stackcollapse`) |
| `--show-importlib` | off | Show the raw `_find_and_load_unlocked` bootstrap tower instead of the default `<import foo.bar>` synthetic frames. Useful when debugging the import machinery itself. See [How-To: Find slow imports](how-to.md#how-to-find-slow-imports). |
| `--perf` | off | Linux only. Sample with Linux perf instead of Chronon's own sampler: Python, native, and kernel stacks, CPU time only |
| `--kernel <BOOL>` | `true` | Linux only. Capture kernel stacks in perf mode (requires `--perf`) |

!!! note "Option interactions"

    `--native` adds native frames to Python stacks. By default, native mode
    filters out libpython internals (the eval loop, object allocator, etc.)
    to keep output focused. Use `--show-python-runtime` to include them.

    `--native-only` skips Python detection entirely and is not combined with `--native`.

    On Linux, `functions` reads ELF `.symtab` when available and falls back to
    `.dynsym`. It never loads DWARF, so it keeps available C/C++ function names
    but omits source lines and inline frames.

!!! note "Perf mode"

    `--perf` records through the kernel's perf events instead of reading the
    target's memory. It captures Python, native, and kernel frames in one
    trace and samples CPU time only (threads that are blocked or sleeping do
    not appear). Add `--subprocesses` to include child processes in the same
    trace. Python frames need perf support in the target: spawned commands
    get `PYTHONPERFSUPPORT=1` automatically. In `--pid` attach mode,
    Python frames resolve only if the target already runs with `-X perf`
    or `PYTHONPERFSUPPORT=1`; otherwise Chronon warns and still records
    the perf stacks it can. All output formats are supported, including binary output
    that `chronon replay` can reprocess. The only stack options that apply
    in perf mode are `--kernel`, `--native-stack-size`, and
    `--show-python-runtime`; flags that tune Chronon's own sampler are
    rejected, including `--mode`,
    `--blocking`, `--native`, `--native-only`, `--native-all-threads`,
    `--native-symbols`, `--native-max-frames`,
    `--no-gc`, `--no-cache`, `--opcodes`,
    `--show-importlib`, `--control`, `--control-mode`,
    `--startup-timeout`, `--poll-interval`, `--merge`, and
    `--merge-downsample`. Unprivileged runs usually need
    `kernel.perf_event_paranoid=-1` or CAP_PERFMON; failures can also
    come from the perf ring-buffer memory-lock budget
    (`kernel.perf_event_mlock_kb`) or an oversized
    `--native-stack-size`. If only kernel stacks are blocked, retry with
    `--kernel false` for user-space stacks only.


`chronon run` selects interpreter ID 0 by default. Add `--subinterpreters`
to include other interpreters. Nested interpreters on one OS thread produce one
stack and one sample weight, with `<interpreter N>` markers identifying their
Python stack segments. Sleeping threads that have released the GIL remain visible
in wall mode.

`--subinterpreters` cannot be combined with `--native-only` or `--perf`. Perf uses
its own sampling path and does not apply interpreter selection. With
`--native --native-all-threads`, excluded interpreter threads can still appear as
native stacks; `--subinterpreters` controls which Python frames are included.

### Output options

For format-specific workflow details, see
[Concepts: Output formats](concepts.md#output-formats).

| Option | Default | Description |
|--------|---------|-------------|
| `--format <FORMAT>`, `-f <FORMAT>` | `flamegraph` | Output format: `flamegraph`, `binary`, `gecko`, `speedscope`, `chrometrace`, `stackcollapse`, `pprof`, `pyroscope`. Repeat once to combine one local format with Pyroscope. |
| `--output <FILE>`, `-o <FILE>` | auto | Output file path. Default: `profile.<ext>` |
| `--binary-compression <BOOL>` | `true` | Enable/disable zstd compression for `binary` output |
| `--gecko-skip-idle` | off | Skip idle threads in Gecko output |
| `--full-filenames` | off | Show full file paths instead of basenames in output (useful when disambiguating identically-named files across packages) |
| `--label <KEY=VALUE>` | none | Attach a label to the captured profile. Repeat for several. |
| `--label-from-env <[LABEL=]ENV_VAR>` | none | Attach a label whose value is read from the target process's environment. `RANK` names the label after the variable; `rank=SLURM_PROCID` renames it. Unset variables are skipped. Repeat for several. |

Pyroscope output uses `http://127.0.0.1:4040` by default.

| Option | Default | Description |
|--------|---------|-------------|
| `--otel-context` | off | Add `trace_id` and `span_id` sample labels from published Python thread context. Requires `-f pyroscope` and Linux x86-64 with glibc. |
| `--pyroscope-base-url <URL>` | `http://127.0.0.1:4040` | Server base URL; Chronon appends the push path |
| `--pyroscope-service-name <NAME>` | generated | Set the `service_name` label |
| `--pyroscope-label <KEY=VALUE>` | none | Add a static label; repeat for several |
| `--pyroscope-label-from-env <[LABEL=]ENV_VAR>` | none | Read a label from the target environment; repeat for several |
| `--pyroscope-tenant-id <TENANT>` | none | Set the `X-Scope-OrgID` tenant header |
| `--pyroscope-basic-auth <USER:PASSWORD>` | none | Use HTTP basic authentication |
| `--pyroscope-bearer-token <TOKEN>` | none | Use bearer-token authentication |
| `--pyroscope-header <KEY=VALUE>` | none | Add an HTTP header; repeat for several |
| `--pyroscope-upload-interval <DURATION>` | `10s` | Set the pprof upload window interval |
| `--pyroscope-upload-timeout <DURATION>` | `10s` | Set the HTTP upload timeout |
| `--pyroscope-queue-size <N>` | `6` | Bound queued upload windows; the oldest is dropped when full |
| `--pyroscope-max-retries <N>` | `3` | Set upload retries per window |

Prefer the authentication environment variables documented below so secrets
do not appear in process listings.

`--otel-context` requires an application that publishes shared OpenTelemetry
context. It does not install instrumentation or export traces. It cannot be
combined with `--perf` or `--native-only`. The option only labels the Pyroscope
stream, even when the run also produces a local profile.

See [Link Pyroscope profiles to OpenTelemetry spans](how-to.md#how-to-link-pyroscope-profiles-to-opentelemetry-spans)
for application requirements and Grafana configuration.

!!! tip "Choose output format before tuning sample settings"

    Start by picking the consumer workflow (`flamegraph`, Gecko, Speedscope, or binary capture).
    Then tune `--rate`, `--duration`, and mode for that workflow.


### Capture metadata

Every profile records the capture timestamp, host, user, pid, and command line.
The recorded user is the owner of the *target* process, so elevated and
cross-user captures identify the profiled user. It is left unset when the owner
can't be resolved. `--label` and
`--label-from-env` add arbitrary key/value labels on top of that; a repeated key
keeps its last value.

Labels are stored per process, so a merge of captures from different ranks keeps
each one distinguishable:

```bash
chronon run --label rank=0 -f binary -o rank0.chronon -- python train.py
chronon run --label rank=1 -f binary -o rank1.chronon -- python train.py
chronon replay --merge rank0.chronon rank1.chronon -f binary -o merged.chronon
```

Metadata round-trips through `chronon replay` and `chronon replay --merge`, and
`chronon replay` prints it in the profile header. The binary format persists it
in full; other formats surface it where their schema allows (a flamegraph
subtitle, Gecko `meta`, Speedscope metadata, and Perfetto annotations). The
Python API exposes it via `Profile.host`, `.user`, `.command_line`, `.labels`,
`.processes`, and `.profiler_version`.

### Subprocess options

For recursive child-process behavior and output naming, see
[How-To: Profile subprocesses](how-to.md#how-to-profile-subprocesses).

| Option | Default | Description |
|--------|---------|-------------|
| `--subprocesses` | off | Track and profile the whole process tree below the target, including Python processes started through non-Python launchers. Normal sampling writes one output per child; perf mode includes child samples in the same output. |
| `--merge` | off | Merge a subprocess tree into one final profile (requires `--subprocesses`) |
| `--merge-downsample <N>` | off | Keep every Nth logical sample per process in merged output (requires `--merge`) |
| `--poll-interval <DURATION>` | `500ms` | How often to scan for new child processes. Accepts unit suffixes (`500ms`, `1s`); bare numbers are milliseconds. |
| `--startup-timeout <DURATION>` | `500ms` | How long to poll for the target's Python runtime to become discoverable. Accepts unit suffixes; bare numbers are milliseconds. |
| `--startup-method <METHOD>` | — | Accepted and ignored for compatibility; startup always polls for Python readiness |


### Control channel options

For runtime control of long-running profiling sessions, see
[How-To: Use the control channel](how-to.md#how-to-use-the-control-channel-for-runtime-commands)
and [Concepts: Runtime control channel](concepts.md#runtime-control-channel).

| Option | Default | Description |
|--------|---------|-------------|
| `--control <SPEC>` | off | Runtime control channel: `fifo:<path>` or `unix:<path>` |
| `--control-mode <MODE>` | OS default (umask applies) | Exact octal permissions, such as `0660` or `0777`; overrides umask |

The control channel lets external processes send commands to a running
profiling session without stopping collection. Two transport types are
supported:

- **`fifo:<path>`**; creates a named pipe (FIFO) for fire-and-forget
  commands. Write a command to the pipe; Chronon reads and executes it.
  No response is sent back.
- **`unix:<path>`**; creates a Unix domain socket for request/response
  interaction. Send a command; receive a structured one-line reply
  (`ok <command> [detail]` or `err <command> <message>`).

Supported commands:

| Command | Description |
|---------|-------------|
| `snapshot` | Flush current data to disk with a sequenced filename, continue profiling. Under `--subprocesses --merge`, fan out to descendants and produce one merged snapshot. |
| `stop` | Stop profiling gracefully |
| `enable` | Resume sample collection (after a previous `disable`) |
| `disable` | Pause sample collection; profiling continues but samples are discarded |

With `--subprocesses`, `snapshot`, `enable`, and `disable` also apply to
the worker profilers. Workers attached while paused start with collection
disabled. Replies include `+N subprocess` for workers that acknowledged the
command and an `incomplete` detail if any worker was unreachable. `stop`
ends the session and shuts down all worker profilers.


### Diagnostic options

| Option | Default | Description |
|--------|---------|-------------|
| `--show-stats` | off | Display detailed error statistics after profiling |
| `--stats-format <FORMAT>` | `text` | Format for `--show-stats`: `text` or machine-readable `json` |
| `--quiet`, `-q` | off | Suppress progress, status, and summary output. Only warnings and errors are still printed. Wins over `--show-stats`. Propagates to subprocess profilers when `--subprocesses` is set. |

Frame-pointer fallback counters report successful recovery steps, not failed
samples. Their reason breakdown identifies missing modules or unusable unwind
metadata. Native unwind issues are reported separately; Framehop does not pair
terminal frame-pointer errors with fallback reasons.

Use `--quiet` for scripts and CI: status lines, per-subprocess attach
chatter, and the final summary all disappear, leaving only warnings and
errors. Pass `-o` so you already know the output path.


### Examples

=== "Latency investigation"

    ```bash
    chronon run --pid 12345 --mode wall --duration 60 --format gecko -o latency.gecko.json
    ```

=== "Blocked syscall investigation"

    ```bash
    chronon run --pid 12345 --syscalls --duration 30 --format gecko -o blocked.gecko.json
    ```

=== "CPU hotspot investigation"

    ```bash
    chronon run --pid 12345 --mode cpu --duration 30 --format flamegraph -o cpu.svg
    ```

=== "Crash / post-mortem"

    ```bash
    chronon dump --core /tmp/core.12345 --native --lib-method auto
    ```

```bash
# Basic: profile a data pipeline, generate flamegraph
chronon run -- python3 pipeline.py

# Attach to a running Jupyter kernel for 60 seconds
chronon run --pid 12345 --duration 60

# CPU mode with hybrid stacks, output to Firefox Profiler
chronon run --pid 12345 --mode cpu --native --format gecko -o profile.gecko.json

# Profile at 10k samples/sec per captured thread for 30 seconds
chronon run --pid 12345 --rate 10k --duration 30

# Profile a module with arguments
chronon run -- python3 -m mypackage.etl --config pipeline.yaml

# Profile all subprocesses in a parallel ETL
chronon run --subprocesses -- python3 parallel_etl.py

# Profile a native binary
chronon run --native-only -- /usr/bin/myapp arg1 arg2

# GIL contention analysis on a training loop
chronon run --pid 12345 --mode gil --duration 60 --format gecko -o gil.gecko.json

# FIFO control channel (fire-and-forget commands)
chronon run --control fifo:/tmp/chronon-ctl -- python3 app.py
echo snapshot > /tmp/chronon-ctl
echo stop > /tmp/chronon-ctl

# Unix socket control channel (request/response)
chronon run --control unix:/tmp/chronon.sock -- python3 app.py
printf 'snapshot\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
# => ok snapshot /tmp/profile.001.svg
printf 'stop\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
# => ok stop
```


---


## `chronon dump`

Capture a single-shot stack trace from a live process or core file. Python stack
dumps always include all interpreters.

```
chronon dump <PID> [OPTIONS]
chronon dump --pid <PID> [OPTIONS]
chronon dump --core <FILE> [OPTIONS]
```

### Target selection

One of these is required:

| Option | Description |
|--------|-------------|
| `<PID>` | Process ID to dump, as a positional shorthand |
| `--pid <PID>`, `-p <PID>` | Process ID to dump (equivalent to positional `<PID>`) |
| `--core <FILE>`, `-c <FILE>` | Core file to analyze (Linux only) |


### Display options

| Option | Default | Description |
|--------|---------|-------------|
| `--locals[=MODE]` | off | Show locals and arguments for function frames; show module globals for top-level module frames under `Globals:`. `--locals` and `--locals=normal` emit user-facing values and expand user objects to their attributes; `--locals=verbose` also surfaces dunder and slot bookkeeping. |
| `--native` | off | Include native (C/C++/Rust) frames |
| `--native-only` | off | Dump native-only stacks, skip Python detection |
| `--native-all-threads` | off | Sample all OS threads, not just Python ones (requires `--native` or `--native-only`) |
| `--native-symbols <LEVEL>` | `full` | Native symbol detail: ELF-exported `dynsym`, all available `functions`, or `full` debug information; unresolved frames use module+offset |
| `--with-gsym` | off | Linux only. Generate missing GSYM files in the background and imply `--native-symbols full`; existing GSYM files are read without this option |
| `--native-stack-size <BYTES>` | engine default | Maximum native stack capture size in bytes (requires `--native` or `--native-only`; max 16 MiB) |
| `--native-max-frames <FRAMES>` | engine default | Maximum native frames to unwind before truncating (requires `--native` or `--native-only`) |
| `--show-python-runtime` | off | Show Python runtime frames (libpython internals) in native mode |
| `--no-gc` | off | Exclude garbage collection frames |
| `--no-source` | off | Don't display source code context alongside frames |
| `--source-context <LINES>` | `0` | Source lines to show before and after the active line (`0` = active line only) |
| `--opcodes` | off | Show bytecode opcodes for Python frames |
| `--syscalls` | off | Show the Linux syscall each thread is blocked in, resolving resources and paths when possible. Live processes only. |
| `--show-importlib` | off | Show the raw `_find_and_load_unlocked` bootstrap tower instead of the default `<import foo.bar>` synthetic frames. |
| `--blocking` | off | Suspend threads during the dump for consistent snapshots |

`--syscalls` reads the live thread snapshots under `/proc`. Descriptor targets
come from `/proc/<tid>/fd`, while pathname arguments require access to
`/proc/<pid>/mem`. Decoding is best-effort: if an argument cannot be read,
Chronon still prints the syscall name and any arguments it could resolve. These
lookups are not atomic with the syscall snapshot, so a target that concurrently
replaces a descriptor or pathname may race the displayed resource. The
syscall snapshot is taken immediately after stack collection and assumes the
target uses the same Linux syscall ABI as the Chronon binary.


### Subprocess options

| Option | Default | Description |
|--------|---------|-------------|
| `--subprocesses` | off | Also dump every descendant of `--pid`, one stack dump per process. By default only Python descendants are dumped; combine with `--native` or `--native-only` to include non-Python processes. Cannot be combined with `--core`. |

A dump is a single instantaneous snapshot, so `--subprocesses` walks the
target's process tree once (no polling) and emits a `Subprocess dump:`
summary line reporting how many descendants were dumped, skipped (vanished
or not Python), and failed to attach.

Each dumped descendant's header includes its lineage in gray. Siblings are
ordered by PID, and their subtrees are kept together:

```text
● Stack dump for PID 63204 (child 5/10 of 63202; 1/2 of 63201; …; 1/1 of 62199)
```

The lineage starts with the immediate parent and ends at the requested PID.
For deep trees, Chronon shows the two nearest relationships and the root
relationship. Non-Python intermediary processes still appear in the lineage
even when their own stacks are skipped.

Because the `--pid` target is treated as the tree root under
`--subprocesses`, it may itself be a non-Python process (a shell wrapper,
a supervisor, a launcher); Chronon prints a one-line warning and continues
the sweep with whatever Python descendants exist. With `--native` or
`--native-only` the root is dumped natively like any other non-Python
process instead.


### Core file options

For core-dump setup and troubleshooting, see
[How-To: Analyze a core dump](how-to.md#how-to-analyze-a-core-dump).

| Option | Default | Description |
|--------|---------|-------------|
| `--lib-method <METHOD>` | `auto` | Library discovery method: `auto`, `rendezvous`, `nt-file` |


### Output

The dump command prints to stdout. For each thread, it shows:

- Thread ID and status badges (GIL, CPU, ERR, WAIT, IDLE)
- Complete call stack with function names, filenames, and line numbers
- Source code context with line numbers around each frame (unless `--no-source`)
- Blank-line separation between frame blocks
- Function locals/arguments and top-level module globals (with `--locals`)
- Bytecode opcodes for Python frames (with `--opcodes`)
- Blocking syscalls and resolved resources (with `--syscalls`, Linux only)


### Examples

```bash
# Quick snapshot of a running process
chronon dump --pid 12345

# Show local variables and arguments for each frame
chronon dump --pid 12345 --locals

# Same, but include interpreter bookkeeping attributes (dunders, slots)
chronon dump --pid 12345 --locals=verbose

# With native frames
chronon dump --pid 12345 --native

# Native frames including libpython internals
chronon dump --pid 12345 --native --show-python-runtime

# Without source context (compact output)
chronon dump --pid 12345 --no-source

# Show more source context around each frame
chronon dump --pid 12345 --source-context 4

# Show bytecode opcodes in frame headers
chronon dump --pid 12345 --opcodes

# Show where threads are blocked in the kernel
chronon dump --pid 12345 --syscalls

# Dump the process and all its descendants (Python children only)
chronon dump --pid 12345 --subprocesses

# Dump the whole process tree, including non-Python children
chronon dump --pid 12345 --subprocesses --native-only

# Analyze a core dump
chronon dump --core /tmp/core.12345

# Core dump with hybrid stacks
chronon dump --core /tmp/core.12345 --native

# Core dump with local variables
chronon dump --core /tmp/core.12345 --locals

# Core dump with specific library discovery
chronon dump --core /tmp/core.12345 --lib-method nt-file
```


---


## `chronon replay`

Replay a binary profile into a different output format. This lets you
capture once with `--format binary` (fastest, lowest overhead) and
produce multiple visualizations later without re-profiling.

```
chronon replay <INPUT> [OPTIONS]
```


### Options

| Option | Default | Description |
|--------|---------|-------------|
| `--format <FORMAT>`, `-f <FORMAT>` | `flamegraph` | Output format: `flamegraph`, `binary`, `gecko`, `speedscope`, `chrometrace`, `stackcollapse`, `pprof` |
| `--output <FILE>`, `-o <FILE>` | auto | Output file path |
| `--binary-compression <BOOL>` | `true` | Enable or disable zstd for binary output, including merged output |
| `--opcodes` | off | Insert synthetic per-frame opcode markers into the replayed output (requires the original profile to have been captured with `--opcodes`) |
| `--full-filenames` | off | Show full file paths instead of basenames in output |
| `--hide-importlib` | off | Drop importlib bootstrap frames from the replayed output. Useful when the binary was captured with `--show-importlib`; under the default capture, the bootstrap frames are already gone and this flag is a no-op. |
| `--merge` | off | Merge multiple input profiles into one output; supported by `binary`, `gecko`, `speedscope`, `chrometrace`, and `pprof` |
| `--merge-downsample <N>` | off | Keep every Nth logical sample per process while merging |

!!! note "Progress and intermediate files"

    Replay progress is written to **stderr** so that pipelines redirecting
    stdout into a file (e.g. `chronon replay profile.bin -f stackcollapse > out.folded`)
    are not corrupted by progress-bar output.

    The `gecko` and `speedscope` replays may create a temporary `.d/`
    sidecar directory next to the output file while streaming records to
    disk. The directory is cleaned up automatically when the replay
    finishes.


### Examples

```bash
# Replay a binary profile as a flamegraph
chronon replay profile.bin -o profile.svg

# Replay to Firefox Profiler format
chronon replay profile.bin --format gecko -o profile.gecko.json

# Replay to Speedscope format
chronon replay profile.bin --format speedscope -o profile.speedscope.json

# Replay to standard pprof format
chronon replay profile.bin --format pprof -o profile.pb.gz

# Merge subprocess spools into another binary profile
chronon replay profile.*.bin --merge --format binary -o merged.bin

# Replay as collapsed stacks with synthetic opcode frames
chronon replay profile.bin --format stackcollapse --opcodes -o profile.folded
```


---


## Environment variables

| Variable | Description |
|----------|-------------|
| `RUST_LOG` | Log level: `error`, `warn`, `info`, `debug`, `trace` |
| `DEBUGINFOD_URLS` | Space-separated list of debuginfod server URLs for symbol resolution |
| `CHRONON_DEBUG_DIRS` | Colon-separated roots to search for GSYM sidecars and `.build-id` debug files |
| `CHRONON_DEBUGINFOD_CACHE_DIR` | Directory for caching downloaded debuginfod files |
| `CHRONON_GSYM_CACHE_DIR` | Override the generated GSYM cache root (default: the XDG cache directory) |
| `CHRONON_WITH_GSYM` | Set to `true` to generate missing GSYM files in the background; existing files are read regardless |
| `CHRONON_MEMORY_READER` | Linux process-memory reader: `process-vm-readv` (default) or `proc-mem`. See [below](#memory-reader) |
| `CHRONON_PYROSCOPE_BASIC_AUTH` | Pyroscope credentials as `USER:PASSWORD` |
| `CHRONON_PYROSCOPE_BEARER_TOKEN` | Pyroscope bearer token |

### Memory reader

Chronon reads the target's memory with `process_vm_readv`, which batches many
scattered reads into one syscall. On a machine that has nearly run out of
hugepages, that syscall can make the kernel take a shared page away from a
forked child of the target instead of splitting it, killing the child. Reading
through `/proc/<pid>/mem` avoids this.

Set `CHRONON_MEMORY_READER=proc-mem` if you hit that crash or are profiling
under hugepage pressure. It is not the default because the procfs path issues
one read per region rather than batching, which is likely slower and has not
been measured.

If the kernel has no `process_vm_readv` at all, Chronon falls back to
`proc-mem` on its own.

## See also

- [Tutorial](tutorial.md)
- [How-To Guides](how-to.md)
- [Concepts](concepts.md)

# Concepts

Background reading that makes the rest click. This page explains the ideas
behind Chronon's features. It is not a tutorial (see [Tutorial](tutorial.md))
and not a reference (see [CLI Reference](cli-reference.md)).


---


## Sampling profiling

Sampling profiling builds a picture of program behavior by periodically
capturing snapshots of the call stack. Rather than instrumenting every function
call and return, the profiler reads the call stack at regular intervals to
record what code is currently running.

This approach rests on a simple principle: functions that consume significant
time will appear frequently in the collected samples. By gathering thousands
of samples over a profiling session, Chronon constructs an accurate statistical
estimate of where time is spent. The more samples collected, the more precise
this estimate becomes.

The main advantage of sampling is that it requires no cooperation from the
target process. There are no decorators to add, no imports to include, no
configuration files to write. You point Chronon at a process and get results.
This makes it practical for production systems where modifying the application
is impractical or risky.


## Profiling modes and thread state

Chronon supports five profiling modes that control which samples are
recorded. Each mode answers a different question about your program's
behavior by filtering samples based on thread state at the moment they
are captured.

The default mode is `wall`, which is the right choice for most situations.
The other modes are specialized tools; use them when you have a specific
hypothesis to test.

### Wall-clock mode

Wall-clock mode (`--mode wall`) records every sample regardless of thread
state. Samples are recorded whether the thread is executing Python code,
blocked on I/O, waiting for a lock, or sleeping. The resulting profile
shows where wall-clock time is spent, including time spent waiting.

Consider a program that fetches data (blocking I/O), then transforms it
(CPU work). In wall mode, `fetch_data` with its 2-second sleep dominates
the profile (~97%) because wall-clock mode measures elapsed time, not CPU
time. This is accurate: if you care about end-to-end latency, the wait
really does account for most of it.

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/modes_wall.svg"
          aria-label="Wall mode flamegraph">
    <img src="../../images/modes_wall.svg" alt="Wall mode flamegraph" />
  </object>
  <div class="caption">Wall mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

### CPU mode

CPU mode (`--mode cpu`) records samples only when the thread is executing
on a CPU core. Samples taken while the thread is sleeping, blocked on I/O,
or waiting are discarded.

With the same fetch-then-transform program, CPU mode flips the picture:
`fetch_data` vanishes entirely (sleep puts the thread off-CPU) and
`transform` takes 100% of CPU samples. The total sample count drops
dramatically, reflecting that the thread was on CPU for only a small
fraction of the run.

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/modes_cpu.svg"
          aria-label="CPU mode flamegraph">
    <img src="../../images/modes_cpu.svg" alt="CPU mode flamegraph" />
  </object>
  <div class="caption">CPU mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

### Comparing wall and CPU profiles

If a function is prominent in **both** wall and CPU profiles, it's a true
computational hotspot. Optimize the algorithm or the code.

If a function is prominent in **wall but absent from CPU**, it's I/O-bound.
It spends most of its time waiting. CPU optimization won't help; consider
async I/O, connection pooling, caching, or reducing wait time instead.

### GIL mode

GIL mode (`--mode gil`) records samples only when the thread holds
Python's global interpreter lock. The GIL is held while executing Python
bytecode. When Python calls into C extensions, the GIL is typically
released during the C computation.

In multi-threaded programs, GIL mode reveals which code is preventing
other threads from running Python bytecode. Since only one thread can hold
the GIL at a time, functions that dominate GIL mode profiles are
monopolizing the interpreter.

Consider a program that does NumPy linear algebra (releases the GIL
during BLAS calls) and a pure-Python aggregation loop (holds the GIL):

| Function | CPU mode | GIL mode |
|----------|----------|----------|
| `matrix_multiply` (NumPy) | **~80%** | **~1%** |
| `python_aggregation` (pure Python) | **~20%** | **~99%** |

`matrix_multiply` nearly vanishes in GIL mode. Even though it uses ~80%
of CPU time, NumPy releases the GIL during the actual BLAS computation.
`python_aggregation` holds the GIL for virtually all of its execution,
blocking all other Python threads.

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/gil_cpu.svg"
          aria-label="CPU mode flamegraph for GIL demo">
    <img src="../../images/gil_cpu.svg" alt="CPU mode flamegraph for GIL demo" />
  </object>
  <div class="caption">CPU mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/gil_gil.svg"
          aria-label="GIL mode flamegraph">
    <img src="../../images/gil_gil.svg" alt="GIL mode flamegraph" />
  </object>
  <div class="caption">GIL mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

### All mode

All mode (`--mode all`) captures every sample (like wall mode) plus
detailed metadata about each thread's state: GIL holder, CPU status,
idle state, and garbage collection activity. This extra data is
particularly useful with the Gecko (Firefox Profiler) output format, which
displays state transitions as timeline markers.

!!! note

    `--format gecko` requires the default `--mode wall` (or no `--mode`
    flag at all). Internally, Chronon captures with full `all`-mode thread
    state so the Firefox Profiler can render GIL/CPU/idle transitions.
    Passing an explicit non-wall `--mode` together with `--format gecko`
    is rejected with a diagnostic; if you need CPU/GIL/exception
    filtering, choose a different format.

### Exception mode

Exception mode (`--mode exception`) records samples only when a thread has
an active exception. This mode requires **Python 3.15**.

Samples are recorded when an exception is being propagated up the call
stack (after `raise` but before being caught), or when code is executing
inside an `except` block. `finally` blocks are only captured when an
exception is actively propagating through them.
### Choosing a mode

| Question you're asking | Mode |
|------------------------|------|
| Where is my program spending time? | `wall` (default) |
| What's actually using the CPU? | `cpu` |
| What's holding the GIL and blocking other threads? | `gil` |
| I need the complete picture with full thread metadata | `all` |
| Where do exceptions cost the most? | `exception` |
| I'm seeing torn stacks in my profile | add `--blocking` |

Start with `wall`. It answers the broadest question and works in every
situation. Switch to a specialized mode when you have a specific hypothesis
to test: "is this function I/O-bound or CPU-bound?" (compare wall vs cpu)
or "is this C extension releasing the GIL?" (compare cpu vs gil).


## Flamegraphs

A flamegraph is a visualization of sampled call stacks. Each rectangle
represents a function. The **width** is proportional to the number of
samples where that function appeared on the stack; wider means more time.

Rectangles are stacked vertically to show the call chain: the bottom
rectangle is the entry point (`<module>`), and each rectangle above it is
a function called by the one below. The **top edge** of the graph shows
the functions that were directly executing when each sample was taken;
these are your hotspots.

- **Wide rectangles at the top:** Functions consuming significant CPU
  time directly. These are the first candidates for optimization.
- **Wide rectangles lower down:** Functions that may not be expensive
  themselves, but call expensive code. Follow the stack upward to find
  the actual hotspot.
- **Narrow "towers":** Deep call chains that don't consume much total
  time. Usually not worth investigating.

The flamegraph is interactive:

- **Hover** to see function name, file, line number, sample count, and
  percentage.
- **Click** to zoom into a subtree (click the bottom bar to zoom out).
- **Search** by function name to filter matching frames.

Flamegraphs are the best starting point for most performance investigations.
They require no additional tools, produce a self-contained file you can
share with teammates, and give an intuitive visual overview of where time
is spent.


## Output formats

Chronon produces output in eight formats. Each serves a different analysis
workflow.

Duration outputs use the average interval between capture rounds. The average
excludes CLI pauses and snapshots. Speedscope and pprof use the interval to
calculate sample durations. Merged replay retains each process's interval.
Gecko retains timestamps and adjusts sample weights relative to its header interval.
Thus, Gecko weights can be fractional when processes have different intervals.

Perfetto retains the recorded timestamps, including gaps from pauses and sample
filters. It permits gaps of up to two intervals between adjacent samples.
Larger gaps end the previous stack one interval after its last sample.
Downsampling increases the interval estimate and retains the original timestamps.
Binary v5 stores per-process intervals in existing metadata. Older readers ignore them.

Pyroscope applies the current average to each new upload. Earlier uploads stay
fixed. SVG and collapsed output retain sample counts. Chronon does not add empty
stacks for elapsed time.

### Flamegraph

The default format. A self-contained, interactive SVG that opens in any
web browser. Best for first-pass hotspot discovery and sharing results.

### Gecko (Firefox Profiler)

JSON output for the [Firefox Profiler](https://profiler.firefox.com/).
Provides timeline views showing how behavior changes over time, call
trees with per-function statistics, flamegraphs with filtering tools,
and marker charts for GIL/CPU/GC state transitions. Best for
understanding behavior over time and GIL contention in multi-threaded
code.

### Speedscope

JSON output for [Speedscope](https://www.speedscope.app/). Offers
Time Order (chronological), Left Heavy (grouped stacks), and Sandwich
(callers + callees of a function) views. Best when you need the Sandwich
view or prefer Speedscope's interface.

### Binary

Compact binary format with optional zstd compression. Cannot be viewed
directly; designed for efficient capture with minimal profiler overhead.
Best for production environments and archiving profiles for later
analysis. Replay later with `chronon replay` to convert into any of the
viewable formats.

### Perfetto trace

Streaming protobuf output for [Perfetto](https://ui.perfetto.dev/). Renders
samples as a timeline of slices that you can scrub through. Useful when you
want to inspect timing relationships between threads or combine Chronon
samples with other data in Perfetto.

### Stackcollapse

Plain-text "collapsed stacks" format consumed by Brendan Gregg's
[FlameGraph toolchain](https://github.com/brendangregg/FlameGraph) and
similar tools. Each line is a semicolon-separated stack with a sample
count. Useful for piping into custom analysis scripts or for tools that
expect this de facto interchange format.

### pprof

Standard gzip-compressed pprof protobuf output for `go tool pprof`, Grafana,
and other pprof-compatible tools. Chronon aggregates identical stacks as it
samples, so memory use depends on unique frames and stacks rather than sample
count. The profile records both exact sample counts and sampled time in
nanoseconds, and includes the source file and line for each symbolized frame.

### Pyroscope

Streams bounded pprof windows to a Grafana Pyroscope server during capture.
Best for continuous or centralized profiling where a local file is not the
primary artifact. Repeat `--format` to pair it with one local output, such as
`-f flamegraph -f pyroscope`, without sampling the target twice.

With `--otel-context`, Pyroscope samples can include the active Python thread's
`trace_id` and `span_id`. The application must publish shared OpenTelemetry
context. Samples without readable, valid context retain no span labels.
The local output does not retain these labels. See the
[OpenTelemetry setup guide](how-to.md#how-to-link-pyroscope-profiles-to-opentelemetry-spans).

### Choosing a format

| Situation | Format |
|-----------|--------|
| First look at a performance problem | `flamegraph` |
| Sharing results with teammates | `flamegraph` |
| Understanding behavior over time | `gecko` |
| GIL contention in multi-threaded code | `gecko` |
| Callers and callees of a specific function | `speedscope` |
| Production capture, minimal overhead | `binary` |
| Inspecting timelines or combining with other Perfetto data | `chrometrace` |
| Custom scripts or FlameGraph toolchain pipelines | `stackcollapse` |
| Existing pprof analysis pipelines | `pprof` |
| Continuous or centralized profiling | `pyroscope` |

When in doubt, use the default `flamegraph`. It works everywhere and
requires no additional tools.


## Native stack unwinding

By default, Chronon captures Python frames only. When a Python function
calls into a C extension, the time spent in C code is attributed to the
calling Python function. This is usually sufficient.

When you need to see *inside* C extensions, Chronon can capture **hybrid
stacks** that interleave Python frames with native (C/C++/Rust) frames in
a single unified trace. With `--native`, each sample captures both the
C-level call stack (using DWARF unwinding) and the Python frame chain,
then merges them. The profiler identifies where Python's bytecode
evaluation loop appears in the native stack and replaces those frames with
the corresponding Python frames.

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/native_python_only.svg"
          aria-label="Python-only flamegraph">
    <img src="../../images/native_python_only.svg" alt="Python-only flamegraph" />
  </object>
  <div class="caption">Python-only - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

<div class="flamegraph-embed flamegraph-embed--scrollable">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/native_hybrid.svg"
          aria-label="Hybrid flamegraph showing Python and native frames">
    <img src="../../images/native_hybrid.svg" alt="Hybrid flamegraph showing Python and native frames" />
  </object>
  <div class="caption">Hybrid mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

Hybrid stacks are valuable when a flamegraph shows a Python function
consuming significant time but you suspect the real work is in a C
extension it calls, when you want to understand the performance
characteristics of a specific C extension, or when you're investigating
overhead in the Python interpreter itself.

The trade-off is that native unwinding adds overhead to each sample
(register capture, DWARF parsing, symbol resolution). For pure Python
profiling, the default Python-only mode is faster and produces cleaner
output.

For implementation details, see
[Internals: Native Stack Unwinding](../internals/native-unwinding.md) and
[Internals: Hybrid Merging](../internals/hybrid-merging.md).


## Local variable inspection

The `chronon dump --locals` flag extends the stack dump with the values
of local variables and function arguments for each Python frame. Values
are read directly from remote memory without executing any code in the
target, making it safe for production processes and core dumps.

Large or deeply nested objects are automatically truncated, and circular
references are detected and annotated. This works on both live processes
and core dumps.


## Blocking vs non-blocking sampling

By default, Chronon samples in non-blocking mode. This keeps target
overhead very low but can produce occasional **torn stacks**: inconsistent
frame chains that occur when threads change stack state mid-read.

Blocking mode (`--blocking`) suspends threads for each sample, reads
stacks, then resumes. This removes torn stacks but increases runtime
slowdown and usually reduces the number of samples collected per second.

Use `--show-stats` first. If `Incomplete walk` errors are low, stay with
the default non-blocking mode. If they are significant for your workload,
switch to blocking mode with a moderate rate (`--rate 1k` or lower).

For implementation details on torn stacks and suspension mechanics, see
[Internals: Blocking vs Non-blocking](../internals/blocking-mode.md).


## Subprocess orchestration

For normal sampling, `--subprocesses` runs a monitor loop that discovers
descendant PIDs and starts child profiler instances for eligible processes.
Child profilers inherit the parent's capture options and write separate output
files.

In `--perf` mode, subprocess profiling uses perf child-process inheritance
instead, so child samples are included in the root output.

For normal sampling, each subprocess gets its own output file. The filename
is derived from the parent's output path with the child's PID inserted before
the extension (e.g. `profile.svg` becomes `profile.45678.svg`).

The `--poll-interval` flag controls how frequently Chronon checks for new
children. The default is 500 ms. Lower values detect children faster but
consume more resources.

When profiling completes, Chronon sends `SIGINT` to all child profiler
instances and waits up to 30 seconds for them to finish writing their
output.

For the full implementation details, see
[Internals: Subprocess Tracking](../internals/subprocess-tracking.md).


## Core dump analysis

When a Python process crashes, the operating system can write a **core
dump**: a snapshot of the process's memory at the moment of the crash.
Chronon can read core dumps and extract full Python stack traces, enabling
post-mortem debugging without a running process. This feature is available
on **Linux only**.

The same code path is used for core dumps and live processes. If Chronon
can profile a running process, it can analyze a core dump from the same
Python version.

To resolve symbols in core dumps, Chronon must find the shared libraries
that were loaded when the process crashed. The `--lib-method` flag
controls library discovery:

- **Rendezvous**: Uses the dynamic linker's `r_debug` structure to find
  loaded libraries. Works in most cases.
- **NT_FILE**: Reads the `NT_FILE` note from the core file, which lists
  memory-mapped files. A fallback when rendezvous fails.
- **Auto**: Tries both methods (default).

For the detailed internals of core-file parsing, memory mapping, and
symbol discovery, see [Internals: Core Dumps](../internals/core-dumps.md).


## Python version compatibility

| Python Version | Standard | Free-threaded |
|----------------|----------|---------------|
| 3.12           | Patched builds only | N/A    |
| 3.13           | Yes      | Yes           |
| 3.14           | Yes      | Yes           |
| 3.15          | Yes      | Yes           |

Chronon relies on CPython's runtime debug-offset table. Upstream CPython 3.12
does not publish the complete table Chronon needs, so only Chronon-patched 3.12
builds work. Upstream CPython 3.13 and newer are supported; earlier versions
are not.

Python 3.15 introduced a canonical debug-offset format. Chronon still validates
and enables each new Python minor version explicitly before claiming support.


## Runtime control channel

The `--control` flag opens a side channel that lets external processes
send commands to a running profiling session without interrupting
collection. This is designed for long-running or indefinite profiling
sessions where you want to take snapshots on demand, pause and resume
sampling, or stop profiling gracefully from another process.

Two transport types are supported:

- **FIFO** (`fifo:<path>`): A named pipe for fire-and-forget commands.
  You write a command to the pipe; Chronon reads and executes it. No
  response is sent back. FIFOs are simple and work with basic shell
  tools (`echo snapshot > /tmp/ctl`).

- **Unix socket** (`unix:<path>`): A Unix domain socket for
  request/response interaction. The sender writes a command and reads a
  one-line reply: `ok <command> [detail]` on success, `err <command>
  <message>` on failure. This is useful when you need confirmation that
  a snapshot was written or when building tooling that reacts to command
  results.

The channel supports four commands: `snapshot` (flush current data to
disk and continue profiling), `stop` (stop gracefully), `enable`
(resume collection), and `disable` (pause collection; samples are
discarded until re-enabled).

The `snapshot` command is particularly useful for continuous monitoring.
Each snapshot captures all data collected so far and writes it to a
sequenced file (e.g., `profile.001.svg`, `profile.002.svg`). Profiling
continues uninterrupted after each snapshot, so you get periodic
checkpoints without restarting the session.

For practical examples, see
[How-To: Use the control channel](how-to.md#how-to-use-the-control-channel-for-runtime-commands).
For the complete flag reference, see
[CLI Reference: Control channel options](cli-reference.md#control-channel-options).

The Python API provides the same snapshot capability through
[`ProfileProcessJob.snapshot()`](../python-api/reference.md#chronon.types.ProfileProcessJob.snapshot),
which uses an internal channel rather than a filesystem transport.


## Controlling sample collection

Two options control how much data Chronon collects, regardless of format.

### Sampling rate

`--rate` sets how frequently each captured thread is sampled. The value
is specified in samples per second per thread and accepts shorthand
suffixes (`1k` for 1,000, `10k` for 10,000, and so on), including
decimals like `12.3k`. The default is `100` (100 samples/sec/thread),
which provides good statistical resolution with low overhead for most
workloads. Set to `0` (or `max`) for maximum rate: Chronon collects as
fast as it can with no sleeping between sampling passes.

Higher sample counts provide finer-grained statistical resolution, which
matters when you need to distinguish events that happen within a few
milliseconds of each other. Lower rates reduce the profiler's own CPU
usage, which matters when profiling on the same machine as the target
and you do not want the profiler competing for cores.

### Duration

`--duration` sets how long to profile. It accepts unit suffixes —
`30`, `30s`, `1.5m`, `250ms`, `2h` — and bare numbers are treated as
seconds. The default is `0`, which means:

- **When launching a command** (`run -- python3 pipeline.py`): profile until
  the process exits.
- **When attaching by PID** (`run --pid`): profile until you press Ctrl+C.

For most performance analysis, even a few seconds at the default rate
provides more than enough samples to identify bottlenecks.

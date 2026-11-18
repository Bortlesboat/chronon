# Concepts

This page explains the concepts behind Chronon's features.
For a guided introduction, see [Tutorial](tutorial.md).
For options and defaults, see [CLI Reference](cli-reference.md).


---


## Sampling profiling

A sampling profiler reads call stacks at intervals.
Each snapshot records the code active at that instant.
Chronon reads those stacks from process memory.

Code that takes more time normally appears in more samples.
Across many samples, their distribution estimates where the program spends time.
More samples can improve that estimate.

The target does not need decorators, imports, or a profiler configuration file.
Chronon can attach to an active process.
This permits capture when application changes are impractical.


## Profiling modes and thread state

Chronon supports five profiling modes that control which samples are
recorded. Each mode answers a different question about your program's
behavior by filtering samples based on thread state at the moment they
are captured.

The default mode is `wall`, which is the right choice for most situations.
The other modes are specialized tools. Use them when you have a specific
hypothesis to test.

### Wall-clock mode

Wall-clock mode (`--mode wall`) records samples regardless of thread state.
It includes Python execution, I/O waits, lock waits, and sleep.
The profile estimates where the program spends wall-clock time.

Consider a program that fetches data (blocking I/O), then transforms it
(CPU work). In wall mode, `fetch_data` with its 2-second sleep dominates
the profile (~97%) because wall-clock mode measures elapsed time, not CPU
time. This is accurate: if you care about end-to-end latency, the wait
really does account for most of it.

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/modes_wall.svg"
          aria-label="Wall mode flamegraph">
    <img src="../images/modes_wall.svg" alt="Wall mode flamegraph" />
  </object>
  <div class="caption">Wall mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

### CPU mode

CPU mode (`--mode cpu`) retains samples with OS state that indicates CPU activity.
It excludes samples from threads that sleep or block on I/O.
On Linux, runnable threads that wait on a run queue also count as CPU activity.

In the same fetch-then-transform program, CPU mode excludes `fetch_data` because its thread sleeps.
`transform` accounts for all CPU samples.
The smaller total sample count reflects the short CPU-active part of the run.

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/modes_cpu.svg"
          aria-label="CPU mode flamegraph">
    <img src="../images/modes_cpu.svg" alt="CPU mode flamegraph" />
  </object>
  <div class="caption">CPU mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

### Comparing wall and CPU profiles

If a function is prominent in **both** wall and CPU profiles, it is a true
computational hotspot. Optimize the algorithm or the code.

If a function dominates wall mode but is absent from CPU mode, inspect its stack for I/O or lock waits.
Possible improvements include async I/O, connection pools, caches, or shorter waits.

### GIL mode

GIL mode (`--mode gil`) records samples only while the thread holds Python's global interpreter lock.
A GIL-enabled interpreter needs that lock for Python bytecode execution.
C extensions can release it during native computation.

In multithreaded programs, GIL mode identifies code that holds the interpreter lock.
In a GIL-enabled interpreter, only one thread can hold that lock at a time.
Code that dominates this profile can prevent Python bytecode execution on other threads.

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
    <img src="../images/gil_cpu.svg" alt="CPU mode flamegraph for GIL demo" />
  </object>
  <div class="caption">CPU mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/gil_gil.svg"
          aria-label="GIL mode flamegraph">
    <img src="../images/gil_gil.svg" alt="GIL mode flamegraph" />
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
    Chronon rejects an explicit non-wall `--mode` with `--format gecko`. If you need CPU/GIL/exception
    filtering, choose a different format.

### Exception mode

Exception mode (`--mode exception`) records samples only when a thread has
an active exception. This mode requires **Python 3.15**.

Chronon records samples during exception propagation or execution inside an `except` block.
It includes `finally` blocks only when an exception propagates through them.

### Choosing a mode

| Question | Mode |
|------------------------|------|
| Where is my program spending time? | `wall` (default) |
| What is actually using the CPU? | `cpu` |
| Which code holds the GIL? | `gil` |
| I need the complete picture with full thread metadata | `all` |
| Where do exceptions cost the most? | `exception` |
| The profile contains inconsistent stacks | add `--blocking` |

Start with `wall`. It answers the broadest question and works in every
situation. Switch to a specialized mode when you have a specific hypothesis
to test: "is this function I/O-bound or CPU-bound?" (compare wall vs cpu)
or "is this C extension releasing the GIL?" (compare cpu vs gil).


## Flamegraphs

A flamegraph is a visualization of sampled call stacks. Each rectangle
represents a function. The **width** is proportional to the number of
samples where that function appeared on the stack. Wider means more time.

Vertical rectangles show the call chain.
The bottom rectangle is the entry point, such as `<module>`.
Each rectangle above it is a callee of the frame below.
The **top edge** shows leaf functions active at capture time.

- **Wide rectangles at the top:** Leaf functions with many samples. Inspect these for direct cost.
- **Wide rectangles lower down:** Callers whose callees account for many samples. Follow the stack upward to inspect those callees.
- **Narrow towers:** Deep call chains with few samples. Their overall cost is usually small.

The flamegraph is interactive:

- **Hover** to see function name, file, line number, sample count, and
  percentage.
- **Click** to zoom into a subtree (click the bottom bar to zoom out).
- **Search** by function name to filter matching frames.

Start with a flamegraph for an overview of hot call paths.
The SVG is self-contained and opens in a browser.


## Output formats

Chronon produces output in eight formats. Each serves a different analysis
workflow.

Duration outputs use the average interval between capture rounds. The average
excludes CLI pauses and snapshots. Speedscope and pprof use the interval to
calculate sample durations. Merged replay retains each process's interval.
Gecko retains timestamps and adjusts sample weights relative to its header interval.
Thus, Gecko weights can be fractional when processes have different intervals.

Perfetto retains the recorded timestamps and preserves gaps from pauses and sample filters. It permits gaps of up to two intervals between adjacent samples.
Larger gaps end the previous stack one interval after its last sample.
Downsampling increases the interval estimate and retains the original timestamps.
Binary v5 stores per-process intervals in existing metadata. Older readers ignore them.

Pyroscope applies the current average to each new upload. Earlier uploads stay
fixed. SVG and collapsed output retain sample counts. Chronon does not add empty
stacks for elapsed time.

### Flamegraph

The default format. A self-contained, interactive SVG that opens in any
web browser. Use it for initial hotspot analysis and reports.

### Gecko (Firefox Profiler)

JSON output for [Firefox Profiler](https://profiler.firefox.com/).
It provides timelines, call trees, flamegraphs, and GIL/CPU/GC markers.
Use it to inspect changes over time and GIL contention in multithreaded code.

### Speedscope

JSON output for [Speedscope](https://www.speedscope.app/). Offers
Time Order (chronological), Left Heavy (grouped stacks), and Sandwich
(callers + callees of a function) views. Best when you need the Sandwich
view or prefer Speedscope's interface.

### Binary

Compact binary format with optional zstd compression. Cannot be viewed
directly. Designed for efficient capture with minimal profiler overhead.
Use it for production capture and saved profiles for later analysis. Replay later with `chronon replay` to convert into any of the
viewable formats.

The current reader accepts only format v5. For archived captures, see
[Binary format compatibility](how-to.md#binary-format-compatibility).

### Perfetto trace

Streaming protobuf output for [Perfetto](https://ui.perfetto.dev/). Renders
samples as a timeline of slices that you can scrub through. Useful when you
want to inspect timing relationships between threads or combine Chronon
samples with other data in Perfetto.

### Stackcollapse

Plain-text "collapsed stacks" format consumed by Brendan Gregg's
[FlameGraph toolchain](https://github.com/brendangregg/FlameGraph) and
similar tools. Each line is a semicolon-separated stack with a sample
count. Use it with custom analysis scripts or tools that accept collapsed stacks.

### pprof

Standard gzip-compressed pprof protobuf output for `go tool pprof`, Grafana,
and other pprof-compatible tools. Chronon aggregates identical stacks as it
samples, so memory use depends on unique frames and stacks rather than sample
count. The profile records both exact sample counts and sampled time in
nanoseconds, and includes the source file and line for each symbolized frame.

See [Analyze profiles with pprof](how-to.md#how-to-analyze-profiles-with-pprof)
for capture, replay, and viewer commands.

### Pyroscope

Streams bounded pprof windows to a Grafana Pyroscope server during capture.
Best for continuous or centralized profiling where a local file is not the
primary artifact. Repeat `--format` to pair it with one local output, such as
`-f flamegraph -f pyroscope`, without sampling the target twice.

See [Send profiles to Pyroscope](how-to.md#how-to-send-profiles-to-pyroscope)
for a local server and upload example.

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
calls into a C extension, the time spent in C code is attributed to its Python caller. This is usually sufficient.

Use **hybrid stacks** to inspect C extensions and their Python callers.
Each sample combines a native stack (C/C++/Rust) with the Python frame chain.
Chronon finds CPython's bytecode evaluation loop in the native stack.
It replaces those runtime frames with the associated Python frames.

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/native_python_only.svg"
          aria-label="Python-only flamegraph">
    <img src="../images/native_python_only.svg" alt="Python-only flamegraph" />
  </object>
  <div class="caption">Python-only - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

<div class="flamegraph-embed flamegraph-embed--scrollable">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/native_hybrid.svg"
          aria-label="Hybrid flamegraph showing Python and native frames">
    <img src="../images/native_hybrid.svg" alt="Hybrid flamegraph showing Python and native frames" />
  </object>
  <div class="caption">Hybrid mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

Use hybrid stacks when a Python function spends time inside a C extension.
They show which native functions account for that work.
They also help with analysis of a specific extension or Python interpreter overhead.

The trade-off is that native unwinding adds overhead to each sample
(register capture, DWARF parsing, symbol resolution). For pure Python
profiling, the default Python-only mode is faster and produces cleaner
output.

For implementation details, see
[Internals: Native Stack Unwinding](../internals/native-unwinding.md) and
[Internals: Hybrid Merging](../internals/hybrid-merging.md).


## Local variable inspection

`chronon dump --locals` adds local variables and function arguments to each Python frame.
Chronon reads values from remote memory.
It does not execute code in the target.
The same read-only inspection works for live processes and core dumps.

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
instances and waits up to 30 seconds for their output to complete.

For the full implementation details, see
[Internals: Subprocess Tracking](../internals/subprocess-tracking.md).


## Core dump analysis

When a Python process crashes, the operating system can write a **core
dump**: a snapshot of the process's memory at the moment of the crash.
Chronon can read core dumps and extract full Python stack traces, for post-mortem analysis without an active process. This feature is available
on **Linux only**.

The same code path is used for core dumps and live processes. If Chronon
can profile an active process, it can analyze a core dump from the same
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
builds work. Upstream CPython 3.13 and newer are supported. Earlier versions
are not.

Python 3.15 introduced a canonical debug-offset format. Chronon still validates
and enables each new Python minor version explicitly before it declares support.


## Runtime control channel

The `--control` flag lets another process send commands during capture.
Use it for long or indefinite sessions that need snapshots, pause and resume commands, or remote stop commands.

Two transport types are supported:

- **FIFO** (`fifo:<path>`): A named pipe for fire-and-forget commands.
  You write a command to the pipe. Chronon reads and executes it. No
  response is sent back. FIFOs are simple and work with basic shell
  tools (`echo snapshot > /tmp/ctl`).

- **Unix socket** (`unix:<path>`): A Unix domain socket for
  request/response interaction. The sender writes a command and reads a
  one-line reply: `ok <command> [detail]` on success, `err <command>
  <message>` on failure. This is useful when you need confirmation that
  a snapshot was written or when tools must act on command results.

The channel supports four commands: `snapshot` (flush current data to
disk and continue profiling), `stop` (stop gracefully), `enable`
(resume collection), and `disable` (pause collection).
Chronon discards samples until collection resumes.

The `snapshot` command is particularly useful for continuous monitoring.
Each snapshot captures all data collected so far and writes it to a
sequenced file (e.g., `profile.001.svg`, `profile.002.svg`). Profiling
continues uninterrupted after each snapshot, so you get periodic
checkpoints within one session.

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

`--rate` sets samples per second for each captured thread.
It accepts shorthand values such as `1k`, `10k`, and decimal values such as `12.3k`.
The default is `100` samples per second per thread.
Set `0` or `max` for the highest rate, without sleep between capture passes.

Higher sample rates help distinguish events that occur within milliseconds of each other.
Lower rates reduce the profiler's CPU use.
This matters when the profiler and target share the same machine.

### Duration

`--duration` sets how long to profile. It accepts unit suffixes —
`30`, `30s`, `1.5m`, `250ms`, `2h` — and bare numbers are treated as
seconds. The default is `0`, which means:

- **Command launch** (`run -- python3 pipeline.py`): profile until
  the process exits.
- **PID attachment** (`run --pid`): profile until you press Ctrl+C.

For most performance analysis, even a few seconds at the default rate
provides more than enough samples to identify bottlenecks.

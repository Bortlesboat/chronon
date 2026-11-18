# Python API Concepts

This page explains the API layers, data model, and design constraints.
For a guided introduction, see [Tutorial](tutorial.md).
For signatures and types, see [API Reference](reference.md).

---

## The three-layer API

Chronon exposes three ways to collect and analyze profiling data from
Python, each designed for a fundamentally different workflow.

[**`profile_process()`**](reference.md#chronon.profile_process) is the
batch API. You supply a PID, an output path, and an optional duration.
It starts a background capture and returns a
[`ProfileProcessJob`](reference.md#chronon.types.ProfileProcessJob).
Use that job to poll the capture state, cancel capture, or wait for completion.

The binary file retains the stacks, status flags, and metadata that the selected capture mode collects.
You can read the file later for analysis.

[**`stream_process()`**](reference.md#chronon.stream_process) is the streaming API.
Supply a PID and iterate over [`SampleRecord`](reference.md#chronon.types.SampleRecord) objects as they arrive.
Each record contains thread snapshots from one capture tick.
Data flows directly to your code without a file.
You can display, aggregate, check, or discard each record.

[**`Profiler`**](reference.md#chronon.types.Profiler) is the low-level live
API. You give it a PID, and it attaches to the process and stays
attached. Each call to
[`sample()`](reference.md#chronon.types.Profiler.sample) takes a single
snapshot of all threads and returns it immediately as a list of
`ThreadSnapshot` objects. There is no file, no loop, no duration. You
control when to sample, how often, and what to do with the result.

The distinction mirrors a real difference in how people use profilers:

- **Batch** is for performance analysis. You profile a production
  process for 30 seconds, transfer the file to your laptop, and analyze it later. The file is the artifact. You want it to be
  complete, compact, and queryable.
  [`profile_process()`](reference.md#chronon.profile_process) plus
  [`read_profile()`](reference.md#chronon.read_profile) gives you this
  workflow.

- **Streaming** is for observability. You build a dashboard that shows
  which function each thread is in, right now. You build a watchdog
  that alerts when repeated samples show a thread in the same function for too long. You build a test harness that checks assertions about thread
  state during integration tests.
  [`stream_process()`](reference.md#chronon.stream_process) gives you
  this workflow with structured per-tick records.

- **Live** is the lowest level. `Profiler` gives you single-shot
  sampling for maximum control. Useful when you need to integrate
  sampling into a custom event loop or need precise control over when
  each sample is taken.

The three layers use the same capture engine for attachment, memory reads, and stack walks.
`profile_process()` adds a background loop and binary file output.
Select the API layer that fits your workflow.

!!! note "When to pick which"

    If you want to generate a flamegraph, compute timing breakdowns, or
    compare two runs, use
    [`profile_process()`](reference.md#chronon.profile_process). If you
    want to process data in real time with structured per-tick records,
    use
    [`stream_process()`](reference.md#chronon.stream_process). If you
    need single-shot sampling for maximum control, use
    [`Profiler`](reference.md#chronon.types.Profiler).

There are also convenience wrappers for profiling the current process:
[`profile_self()`](reference.md#chronon.profile_self) and
[`stream_self()`](reference.md#chronon.stream_self). These call
`profile_process()` and `stream_process()` with `os.getpid()` and
handle lifecycle management automatically.

---

## Samples, frames, and the sampling model

The fundamental unit of data in Chronon is the **sample**. A sample is a
snapshot of one thread's state at one instant in time. It captures:

- Which thread was observed (the OS thread ID).
- The thread's activity (a set of status flags: GIL held, on CPU,
  exception active, garbage collection running, GIL requested).
- Where the thread was in its code (the call stack, as a list of
  frames).
- When the observation happened (a timestamp).

A capture session collects many samples.
Their distribution estimates where the program spends time.
A leaf function in 40% of samples accounts for approximately 40% of sampled thread time.
The capture mode determines which thread states contribute to that estimate.

### Frames and their ordering

Each sample contains **frames** in innermost-first order.
Index 0 identifies the leaf function active at capture time.
The last frame is the outermost caller, typically `<module>` or `main`.
Chronon walks from `current_frame` through `previous` pointers to produce that order.

For a call chain `main` → `process_data` → `sort_array`, the first frame is `sort_array`.
The last frame is `main`.

### Status flags

The boolean flags on each sample tell you what the thread's runtime
state was at the moment of capture:

- **`has_gil`**: the thread held the Global Interpreter Lock.
  On Python 3.15, Chronon reads a field directly from the thread state.
  On earlier versions, it compares the thread's address with the interpreter's
  `gil_holder_tstate` pointer.

- **`on_cpu`**: the OS state indicated CPU activity for the thread.
  On Linux, this includes runnable threads that wait on a run queue.
  Chronon reads `/proc` on Linux or uses `proc_pidinfo` on macOS.

  Only modes that need CPU state populate this flag.
  The Python API's `SamplingMode.All`
  maps to CLI wall mode and does not collect CPU state.
  Use CLI `--mode all` for CPU percentages across wall-clock samples.
  `SamplingMode.CpuOnly` retains only on-CPU samples.

- **`has_exception`**: the thread had an active exception, either
  during propagation or inside an `except` block.

- **`in_gc`**: an interpreter in the sample was in garbage collection.
  This flag describes interpreter state, not each thread's activity.
  With subinterpreters, Chronon combines the flags from all interpreter
  segments on the same OS thread.

- **`gil_requested`**: the thread waited to acquire the GIL.

These flags serve two purposes: they are the mechanism behind sampling
modes (CPU mode keeps only samples where `on_cpu` is true), and they
are metadata you can use in your own analysis to understand runtime
behavior.

### What `sample_count` means

`sample_count` is the number of **per-thread records**, not the number
of sampling ticks. If one tick captures 6 threads, that tick contributes
6 to `sample_count`. This applies to both `Profile.sample_count` and
`ProfileRunResult.sample_count`.

### Live samples vs recorded samples

The API layers use two sample representations:

- **Streaming and live APIs** return
  [`ThreadSnapshot`](reference.md#chronon.types.ThreadSnapshot) objects via
  [`SampleRecord.threads`](reference.md#chronon.types.SampleRecord) (from
  `stream_process()`) or directly from
  [`Profiler.sample()`](reference.md#chronon.types.Profiler.sample). Each
  snapshot contains the thread's status flags and a `frames` list of
  [`FrameSnapshot`](reference.md#chronon.types.FrameSnapshot) objects. Live
  frames include an `is_native` flag that tells you whether the frame
  came from Python code or from a native (C/C++/Rust) extension.

- **Recorded profiles** (from
  [`read_profile()`](reference.md#chronon.read_profile)) are iterable
  over [`Sample`](reference.md#chronon.types.Sample) objects, each with
  [`Frame`](reference.md#chronon.types.Frame) objects. The recorded
  representation retains `is_native` and carries richer position data:
  `Frame` objects have `column`, `end_line`, `end_column`, and `opcode`
  properties that live snapshots do not carry. These extra fields come
  from the binary format, which stores the full position information
  that CPython's line table provides.

The trade-off is intentional. The live API optimizes for speed and
simplicity at the point of capture. The recorded API optimizes for
richness and convenience at the point of analysis.

---

## Cumulative time vs self time

Chronon computes both cumulative time and self time.
Use them to distinguish a function's direct work from work in its callees.

**Cumulative time** (also called inclusive time) estimates the time that a function appears anywhere in the call stack.
If `process_data` calls `sort_array`, a sample inside `sort_array` contributes to both functions.
Use cumulative time to find callers whose work includes expensive callees.

**Self time** (also called exclusive time) estimates time with a function at the top of the stack.
That function is the leaf frame.
If `process_data` calls `sort_array`, samples inside that call give self-time credit only to `sort_array`.

Here is a concrete example. Suppose you profile a program and get
1000 samples:

```
process_data → sort_array     600 samples
process_data → validate       200 samples
process_data (leaf)           100 samples
main → setup                  100 samples
```

The time breakdown is:

| Function | Cumulative time | Self time |
|----------|----------------|-----------|
| `main` | 1000 (100%) | 0 (0%) |
| `process_data` | 900 (90%) | 100 (10%) |
| `sort_array` | 600 (60%) | 600 (60%) |
| `validate` | 200 (20%) | 200 (20%) |
| `setup` | 100 (10%) | 100 (10%) |

Notice that `main` has 100% cumulative time (it is in every stack) but
0% self time because it is never the leaf. This
is normal for entry-point functions. They are responsible for everything
but do nothing themselves.

`process_data` has 90% cumulative time but only 10% self time. Most of
its time is spent in callees (`sort_array` and `validate`). The 10% self
time represents work it does directly, between calls to its children.

In this example, `process_data` accounts for its own work and work in `sort_array`.
Cumulative time includes both parts.
Self time includes only the work directly in `process_data`.

### When to use which

Use **cumulative time** when you want to understand the high-level
structure of where time goes. "Which subsystem is slow?" "Which API
endpoint takes the longest?" These are cumulative-time questions.

Use **self time** to find the code that accounts for time directly.
It answers questions such as which line needs optimization.

High cumulative time with low self time indicates that callees account for most of a function's cost.
Inspect those callees or change how the function calls them.
High self time indicates work inside the function itself.
Inspect its code for optimization opportunities.

### Accessing timing data

In the current API, you access timing data when you iterate over a `Profile`
directly. Each `Sample` carries per-thread state flags and a stack of
`Frame` objects, so you can compute your own aggregations and build
custom timing breakdowns.

See [How-To: Find where time goes](how-to.md#how-to-find-out-why-your-program-is-slow)
for practical examples.

---

## Sampling modes and what they filter

A sampling mode tells Chronon which samples to keep and which to
discard. The filtering happens at collection time, based on the thread's
status flags at the moment each sample is taken.

### [`SamplingMode.All`](reference.md#chronon.types.SamplingMode) (the default)

Keeps every sample regardless of thread state. It includes compute time,
I/O waits, sleep, and GIL waits. This mode maps to CLI `--mode wall`.
It collects Python status flags without a CPU-state lookup.
The `on_cpu` flag therefore remains `False`.
CLI `--mode all` additionally collects CPU state for the same wall-clock view.

### [`SamplingMode.CpuOnly`](reference.md#chronon.types.SamplingMode)

Keeps samples whose OS state indicates CPU activity (`on_cpu` is true).
It excludes threads that sleep or block on I/O or locks.
On Linux, runnable threads that wait on a run queue also count as CPU activity.

Compare this profile with an All-mode profile of the same workload.
A function prominent in wall samples but absent from CPU samples can indicate
off-CPU time. Percentages in the two profiles use different denominators.
Their difference does not directly measure a function's wait time.
The CLI equivalent is `--mode cpu`.

### [`SamplingMode.GilOnly`](reference.md#chronon.types.SamplingMode)

Keeps samples where the thread holds the GIL.
This identifies code paths that hold the interpreter lock.
Other threads in a GIL-enabled interpreter cannot execute Python bytecode while that lock is held.

Use GilOnly to inspect contention: if a C extension releases
the GIL during computation, its Python wrapper will not appear in a
GIL-only profile, even though it uses CPU time. This is the same
distinction described in the [Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)
guide, where `matrix_multiply` (NumPy, releases GIL) nearly vanishes in
GIL mode while `python_aggregation` (pure Python, holds GIL) dominates.

### [`SamplingMode.Exception`](reference.md#chronon.types.SamplingMode)

Keeps samples where the thread has an active exception.
This requires Python 3.15, which exposes the necessary thread state through debug offsets.
Use it to inspect exception handling costs, such as exceptions for control flow.

### Modes and the CLI

The Python API's `SamplingMode` enum maps directly to the CLI's
`--mode` flag:

| Python API | CLI flag |
|------------|----------|
| `SamplingMode.All` | `--mode wall` |
| `SamplingMode.CpuOnly` | `--mode cpu` |
| `SamplingMode.GilOnly` | `--mode gil` |
| `SamplingMode.Exception` | `--mode exception` |

The Python API's `All` and the CLI's default `wall` use the same mode.
The Python API has no separate equivalent of CLI `--mode all`.
Use a CLI capture when analysis requires CPU flags across unfiltered samples.

---

## The binary profile format and why it exists

When you call `profile_process()`, Chronon does not return a list of
samples. It writes a binary file and returns a job handle. This can
seem like an inconvenient extra step, but it is a deliberate design
choice driven by two constraints.

**Constraint 1: collection must be fast.** The profiler can collect thousands of samples per second alongside the target.
Serialization time delays the next sample.
The binary writer uses preallocated buffers, varint encoding, delta compression, and run-length encoding to reduce this cost.
Python objects such as lists and class instances add allocation and garbage collection overhead.

**Constraint 2: analysis needs can change.** A capture can support cumulative time, self time, thread analysis, runtime statistics, collapsed stacks, and opcode counts.
The binary format retains collected samples, frames, timestamps, and selected status flags.
It cannot recover data that the capture mode omitted.

The workflow is:

1. **Collect fast**: `profile_process()` writes the binary file during
   profiling in a background thread.
2. **Synchronize**: `job.wait()` returns a `ProfileRunResult` once the
   file is complete.
3. **Analyze later**: `read_profile()` loads the file into a `Profile`
   object in memory, and you iterate or aggregate the data however you
   need.

This separation of concerns is the same principle behind database
write-ahead logs, compiler intermediate representations, and scientific
data formats like HDF5. The write path is optimized for throughput. The
read path is optimized for flexibility.

For details on the binary format's structure (header, delta-compressed
samples, string and frame tables, optional zstd compression), see
[Internals: Binary Profile Format](../internals/binary-format.md).

---

## The job and stream lifecycle

The batch and streaming APIs return objects that control the capture lifecycle.
Use them to start and stop capture and handle errors.

### Batch: `ProfileProcessJob`

`profile_process()` returns immediately with a
[`ProfileProcessJob`](reference.md#chronon.types.ProfileProcessJob). The
sampling runs in a background thread. You interact with the job through
three methods:

- **`poll()`** returns the current
  [`JobState`](reference.md#chronon.types.JobState) (`Pending`, `Running`,
  `Done`, `Failed`, `Cancelled`) without blocking.
- **`cancel()`** requests early termination. The profiler stops sampling
  and writes the data collected so far.

- **`snapshot(output=None)`** captures a point-in-time snapshot of all
  data collected so far and writes it to disk, while capture continues. Returns the `Path` to the snapshot file. If `output` is
  `None`, filenames are generated sequentially (`profile.001.bin`,
  `profile.002.bin`, etc.). This is the programmatic equivalent of the
  CLI's `--control` channel `snapshot` command.

- **`wait(timeout)`** blocks until the job finishes and returns a
  [`ProfileRunResult`](reference.md#chronon.types.ProfileRunResult) with the
  final sample count, duration, and output path.

Treat `wait()` as the synchronization point: after it returns, the
output file is guaranteed to be complete and safe to read.

### Streaming: `ProcessRecordStream`

`stream_process()` returns a
[`ProcessRecordStream`](reference.md#chronon.types.ProcessRecordStream), which
is both an iterator and a context manager. Each iteration yields a
[`SampleRecord`](reference.md#chronon.types.SampleRecord) with thread snapshots from one tick. The stream ends when the duration
expires, the target exits, or you call `close()`.

Use it as a context manager to ensure cleanup:

```python
with chronon.stream_process(pid, duration_secs=5.0) as records:
    for record in records:
        # process each tick
        pass
```

### Self-profiling helpers

`profile_self()` is a context manager that wraps `profile_process()` for
the current process. It starts profiling on entry and cancels it on exit:

```python
with chronon.profile_self("output.bin") as job:
    # your workload runs here
    pass
# job.wait() has been called; output.bin is ready
```

`stream_self()` is the equivalent for `stream_process()`, for the current process.

---

## Live data vs recorded data

Each API layer returns types suited to its workflow.
The differences below help you select the right layer.

### Live API: snapshot classes

`Profiler.sample()` and `stream_process()` return
[`ThreadSnapshot`](reference.md#chronon.types.ThreadSnapshot) objects. Each
snapshot contains the thread's ID, status flags, and a list of
[`FrameSnapshot`](reference.md#chronon.types.FrameSnapshot) entries.

A `FrameSnapshot` has four fields: `function`, `file`, `line`, and
`is_native`. The flag tells you whether a frame came from Python code or
from a native (C/C++/Rust) extension. This is useful in live monitoring
scenarios where you want to distinguish "thread is in Python code" from
"thread is deep in a C library."

### Recorded API: classes with rich data

Iteration over a `Profile` yields
[`Sample`](reference.md#chronon.types.Sample) objects, each with
[`Frame`](reference.md#chronon.types.Frame) objects. They also expose
`is_native` and carry data that live frames do not: `end_line`, `column`,
`end_column`, and `opcode`.
This information comes from the binary format's frame table, which
stores the full source position extracted from CPython's line table.

The recorded `opcode` field identifies the bytecode instruction active in each frame.
Capture with `opcodes=True` to include it.
Live frames omit this field to avoid the additional capture cost.

The trade-off is intentional. The live API optimizes for speed and
simplicity at the point of capture. The recorded API optimizes for
richness and convenience at the point of analysis.

---

## Native stack unwinding

By default, Chronon captures Python frames only.
Time inside a C extension appears at its Python caller.
The profile does not show individual C functions.

Set `native=True` on [`profile_process()`](reference.md#chronon.profile_process),
[`stream_process()`](reference.md#chronon.stream_process), or [`Profiler`](reference.md#chronon.types.Profiler) to include native frames.
Chronon combines the Python frame chain and native stack into one hybrid stack.
It finds CPython's bytecode evaluation loop in the native stack and replaces those frames with Python frames.
The result retains native frames from extensions, system libraries, and the Python runtime.

This is valuable when:

- You suspect a C extension is the real bottleneck, but the Python-only
  profile just shows the wrapper function.
- You want to see which BLAS routine NumPy calls, or which SSL
  function is slow.
- You want to inspect interpreter overhead (object allocation, garbage
  collection internals, bytecode dispatch).

Native capture briefly suspends target threads for register and stack reads.
This adds overhead compared with default Python capture, which reads memory while target threads remain active.
High sample rates can increase that overhead.
For pure Python analysis, keep `native=False`.

For the full story on how native unwinding works internally, see
[Internals: Native Unwinding](../internals/native-unwinding.md) and
[Internals: Hybrid Merging](../internals/hybrid-merging.md). For
practical guidance on when and how to use it, see
[Native Profiling](../guide/concepts.md#native-stack-unwinding).

---

## Opcodes and bytecode-level profiling

Set `opcodes=True` in [`profile_process()`](reference.md#chronon.profile_process) to record each frame's active bytecode instruction.
Opcode data provides more detail than function or line totals.

### What opcodes reveal

Every line of Python source code compiles to one or more bytecode
instructions. A line like `result = a + b * c` can compile to
`LOAD_FAST`, `LOAD_FAST`, `BINARY_OP` (multiply), `LOAD_FAST`,
`BINARY_OP` (add), `STORE_FAST`. With opcode profiling, you can see
which of those instructions is actually hot.

Python 3.11+ includes a specialization mechanism: CPython's
**specializing adaptive interpreter** rewrites bytecodes at runtime.
A `BINARY_OP` that always sees integers gets specialized to
`BINARY_OP_ADD_INT`. With opcode capture, you can see which
specializations the interpreter chose, and whether a particular
operation failed to specialize (fell back to the generic path).

### Accessing opcode data

For a capture with `opcodes=True`, iterate over the samples and inspect `Frame.opcode`.
First, call `profile.has_opcodes()` to confirm that the file contains opcode data.

Opcode capture adds a small amount of overhead per sample (one extra
memory read per frame to extract the instruction pointer), which is why
it is off by default. For routine profiling, line-level granularity is
usually sufficient. Opcode-level analysis is for when you need to go
deeper.

---

## Relationship to the CLI

The Python API and the `chronon` command-line tool are two interfaces to
the same profiling engine. They share the same Rust core, the same
memory-reading code, the same frame-walking logic, and the same output
format writers.

The mapping is straightforward:

| Python API | CLI equivalent |
|------------|----------------|
| `profile_process(pid, "out.bin")` | `chronon run --pid <pid> --format binary -o out.bin` |
| `profile_process(pid, "out.bin", mode=SamplingMode.CpuOnly)` | `chronon run --pid <pid> --format binary --mode cpu -o out.bin` |
| `profile_process(pid, "out.bin", native=True)` | `chronon run --pid <pid> --format binary --native -o out.bin` |
| `stream_process(pid)` | *No CLI equivalent. Use the streaming API.* |
| `Profiler(pid).sample()` | `chronon dump --pid <pid>` |
| `read_profile("out.bin")` | *No CLI equivalent. Use the analysis API.* |

These rows compare workflows. The default capture intervals and durations differ.
`profile_process()` defaults to 1,000 microseconds and five seconds.
`chronon run` defaults to 100 Hz and capture until exit or interruption.

The CLI can produce output formats that the Python API cannot (SVG
flamegraphs, Gecko JSON, Speedscope JSON) because those formats are
primarily for visual consumption, not programmatic analysis. The Python
API can do things the CLI cannot (live per-sample inspection, custom
aggregations, integration with Python data tools). Together they cover
the full range from quick command-line investigation to deep programmatic
analysis.

The key insight is that `profile_process()` with the default binary
format produces the exact same file that `chronon run --format binary`
does. You can profile with the CLI and analyze with the Python API, or
profile with the Python API and visualize with external tools. The binary
format is the common interchange point.

---

## See also

- **[Tutorial](tutorial.md)**: hands-on walkthrough of the API.
- **[How-To Guides](how-to.md)**: practical recipes for common tasks.
- **[API Reference](reference.md)**: complete reference for every
  class, function, and type.
- **[Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)**: detailed guide
  to wall, CPU, GIL, and exception modes.
- **[Native Profiling](../guide/concepts.md#native-stack-unwinding)**: when and how
  to capture C extension frames.
- **[Internals: Sampling Python](../internals/sampling-python.md)**:
  how the sampling loop works under the hood.
- **[Internals: Binary Format](../internals/binary-format.md)**:
  structure of the binary profile file.

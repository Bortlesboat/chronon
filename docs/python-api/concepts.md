# Python API Concepts

This page explains the ideas behind Chronon's Python API: why it is
shaped the way it is, how the pieces fit together, and what trade-offs
drove the design. It is not a tutorial (for that, see
[Tutorial](tutorial.md)) and not a reference (see
[API Reference](reference.md)). It is background reading; the kind of
thing that makes the rest of the documentation click.

---

## The three-layer API

Chronon exposes three ways to collect and analyze profiling data from
Python, each designed for a fundamentally different workflow.

[**`profile_process()`**](reference.md#chronon.profile_process) is the
batch API. You give it a PID, an output path, and an optional duration; it
launches a background sampling job, writes a binary file, and returns a
[`ProfileProcessJob`](reference.md#chronon.types.ProfileProcessJob) that you
can poll, cancel, or wait on. This is "profile now, analyze later." The
binary file captures everything; every sample, every thread state flag,
every frame; so you can slice it any way you want after the fact.

[**`stream_process()`**](reference.md#chronon.stream_process) is the
streaming API. You give it a PID and iterate over
[`SampleRecord`](reference.md#chronon.types.SampleRecord) objects as they
arrive in real time. Each record contains one tick's worth of thread
snapshots. There is no file; data flows directly from the target to
your code. You decide what to do with each record: display it, aggregate
it, check invariants, or discard it.

[**`Profiler`**](reference.md#chronon.types.Profiler) is the low-level live
API. You give it a PID, and it attaches to the process and stays
attached. Each call to
[`sample()`](reference.md#chronon.types.Profiler.sample) takes a single
snapshot of all threads and returns it immediately as a list of
`ThreadSnapshot` objects. There is no file, no loop, no duration. You
control when to sample, how often, and what to do with the result.

The distinction mirrors a real difference in how people use profilers:

- **Batch** is for performance analysis. You profile a production
  process for 30 seconds, transfer the file to your laptop, and spend
  an afternoon querying it. The file is the artifact. You want it to be
  complete, compact, and queryable.
  [`profile_process()`](reference.md#chronon.profile_process) plus
  [`read_profile()`](reference.md#chronon.read_profile) gives you this
  workflow.

- **Streaming** is for observability. You build a dashboard that shows
  which function each thread is in, right now. You build a watchdog
  that alerts when a thread has been stuck in the same function for too
  long. You build a test harness that checks assertions about thread
  state during integration tests.
  [`stream_process()`](reference.md#chronon.stream_process) gives you
  this workflow with structured per-tick records.

- **Live** is the lowest level. `Profiler` gives you single-shot
  sampling for maximum control; useful when you need to integrate
  sampling into a custom event loop or need precise control over when
  each sample is taken.

The three layers share the same underlying engine. `profile_process()`
does the same attach, the same memory reads, the same frame walking as
`stream_process()` and `Profiler`; it just wraps it in a background loop,
pipes the output through the binary format writer, and runs it in a
background thread. Choosing between them is about your workflow, not
about capability.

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
- What the thread was doing (a set of status flags: GIL held, on CPU,
  exception active, garbage collection running, GIL requested).
- Where the thread was in its code (the call stack, as a list of
  frames).
- When the observation happened (a timestamp).

A profiling session collects thousands of these samples. The aggregate
gives you a statistical picture of where the program spends time. A
function that appears at the top of the stack in 40% of samples is,
roughly speaking, responsible for 40% of the execution time. This is the
core principle of sampling profiling: frequency of observation
approximates fraction of time.

### Frames and their ordering

Each sample contains a list of **frames**, ordered innermost-first. The
frame at index 0 is the function that was actually executing when the
sample was taken; the leaf of the call tree. The last frame is the
outermost caller, typically `<module>` or `main`. This ordering matches
the direction that the profiler walks the stack: it starts at
`current_frame` (the top) and follows `previous` pointers down to the
bottom.

If you think of a call stack as a physical stack of papers on a desk,
`frames[0]` is the top sheet; the thing you see first. The bottom
sheet is the entry point that started the whole chain of calls.

### Status flags

The boolean flags on each sample tell you what the thread's runtime
state was at the moment of capture:

- **`has_gil`**; the thread held the Global Interpreter Lock.
  Chronon determines this differently depending on the Python version:
  on 3.15 it reads a field directly from the thread state; on earlier
  versions it compares the thread's address against the interpreter's
  `gil_holder_tstate` pointer.

- **`on_cpu`**; the thread was running on a CPU core, not sleeping
  or blocked on I/O. This requires asking the operating system (reading
  `/proc` on Linux, calling `proc_pidinfo` on macOS). It is only
  populated in modes that need it (CPU and All).

- **`has_exception`**; the thread had an active exception, either
  being raised or being handled inside an `except` block.

- **`in_gc`**; the garbage collector was running. This is a
  process-wide flag, not per-thread.

- **`gil_requested`**; the thread was waiting to acquire the GIL.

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

There are two representations of a sample, corresponding to the API
layers:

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
  over [`Sample`](reference.md#chronon.types.Sample) objects, each containing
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

This is the single most important concept for making sense of profiling
results. Chronon computes both, and understanding the difference is
essential.

**Cumulative time** (also called inclusive time) for a function is the
total time that the function appears *anywhere* in the call stack. If
`process_data` calls `sort_array`, and a sample is taken while
`sort_array` is executing, both `sort_array` and `process_data` get
counted. Cumulative time tells you who is *responsible* for the time
being spent.

**Self time** (also called exclusive time) for a function is the time
that the function is at the *top* of the stack; the leaf frame, the
thing actually executing. If `process_data` calls `sort_array`, only
`sort_array` gets self-time credit during that call. Self time tells you
who is *doing the work*.

Here is a concrete example. Suppose you profile a program and get
1000 samples:

```
process_data → sort_array     600 samples
process_data → validate       200 samples
process_data (leaf)           100 samples
main → setup                  100 samples
```

The timing breakdown would be:

| Function | Cumulative time | Self time |
|----------|----------------|-----------|
| `main` | 1000 (100%) | 0 (0%) |
| `process_data` | 900 (90%) | 100 (10%) |
| `sort_array` | 600 (60%) | 600 (60%) |
| `validate` | 200 (20%) | 200 (20%) |
| `setup` | 100 (10%) | 100 (10%) |

Notice that `main` has 100% cumulative time (it is in every stack) but
0% self time (it is never the leaf; it always calls something). This
is normal for entry-point functions. They are responsible for everything
but do nothing themselves.

`process_data` has 90% cumulative time but only 10% self time. Most of
its time is spent in callees (`sort_array` and `validate`). The 10% self
time represents work it does directly, between calls to its children.

An analogy: imagine a manager who delegates most tasks. If you ask "who
is responsible for this project taking 9 months?", the answer is the
manager (cumulative time). If you ask "who actually wrote code?", the
answer is the engineers the manager delegated to (self time).

### When to use which

Use **cumulative time** when you want to understand the high-level
structure of where time goes. "Which subsystem is slow?" "Which API
endpoint takes the longest?" These are cumulative-time questions.

Use **self time** when you want to find the actual bottleneck; the line
of code where the CPU is spending cycles. "Which line should I
optimize?" is a self-time question.

A function with high cumulative time but low self time is a
*coordinator*: it delegates to expensive callees. A function with high
self time is a *worker*: it does the expensive computation itself. Both
are worth knowing, but they call for different responses. Optimizing a
coordinator means restructuring what it calls; optimizing a worker means
improving the code inside it.

### Accessing timing data

In the current API, you access timing data by iterating over a `Profile`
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

Keeps every sample regardless of thread state. This is equivalent to
wall-clock profiling: it includes time spent computing, waiting for I/O,
sleeping, waiting for the GIL, and everything else. All mode also
attaches the full set of status flags to each sample, which is why it is
the default for the Python API (and why the CLI's `--mode all` produces
the richest data for tools like the Firefox Profiler).

### [`SamplingMode.CpuOnly`](reference.md#chronon.types.SamplingMode)

Keeps only samples where the thread was executing on a CPU core
(`on_cpu` is true). Threads that are sleeping, blocked on I/O, or
waiting for a lock are filtered out. The resulting profile shows pure
compute time with all idle periods removed.

This mode is particularly revealing when compared against an All-mode
profile of the same workload. If a function appears in 80% of All
samples but 5% of CpuOnly samples, you know it spends almost all of
its time waiting, not computing. The CLI equivalent is `--mode cpu`.

### [`SamplingMode.GilOnly`](reference.md#chronon.types.SamplingMode)

Keeps only samples where the thread holds the GIL. This reveals which
code paths monopolize the interpreter lock. In a multi-threaded program,
the GIL-holding thread is the one executing Python bytecode; all other
Python threads are waiting.

GilOnly is useful for diagnosing contention: if a C extension releases
the GIL during computation, its Python wrapper will not appear in a
GIL-only profile, even though it uses CPU time. This is the same
distinction described in the [Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)
guide, where `matrix_multiply` (NumPy, releases GIL) nearly vanishes in
GIL mode while `python_aggregation` (pure Python, holds GIL) dominates.

### [`SamplingMode.Exception`](reference.md#chronon.types.SamplingMode)

Keeps only samples where the thread has an active exception. This
requires Python 3.15, because earlier versions do not expose the
necessary thread state fields through the debug offsets. Exception mode
is specialized but valuable: it isolates the fraction of your program's
execution that involves exception handling, which can be surprisingly
expensive in code that uses exceptions for control flow (like
`StopIteration` in iterators, or try/except patterns for validation).

### Modes and the CLI

The Python API's `SamplingMode` enum maps directly to the CLI's
`--mode` flag:

| Python API | CLI flag |
|------------|----------|
| `SamplingMode.All` | `--mode all` (also `--mode wall` for samples without extra metadata) |
| `SamplingMode.CpuOnly` | `--mode cpu` |
| `SamplingMode.GilOnly` | `--mode gil` |
| `SamplingMode.Exception` | `--mode exception` |

The Python API defaults to `All` rather than `wall` because programmatic
users typically want the full metadata (all status flags on every sample)
for downstream analysis. The CLI defaults to `wall` because most
command-line users want a simple flamegraph and do not need the extra
metadata overhead.

---

## The binary profile format and why it exists

When you call `profile_process()`, Chronon does not return a list of
samples. It writes a binary file and returns a job handle. This might
seem like an inconvenient extra step, but it is a deliberate design
choice driven by two constraints.

**Constraint 1: collection must be fast.** The profiler runs alongside
the target process, sampling thousands of times per second. Every
microsecond spent on serialization is a microsecond that delays the next
sample. The binary format is designed for fast *writing*: it uses
pre-allocated buffers, varint encoding, delta compression, and run-length
encoding to minimize the per-sample cost. Building Python objects
(lists, strings, class instances) during collection would be far more
expensive and would also create GC pressure in the profiler process
itself.

**Constraint 2: you do not know what questions you will ask.** When
profiling starts, you do not know whether you will want cumulative time,
self time, per-thread breakdowns, runtime statistics, collapsed stacks,
opcode counts, or something else entirely. The binary format captures
*everything*; all samples, all frames, all status flags, all
timestamps; so you can query it any way you want without re-profiling.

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
data formats like HDF5. The write path is optimized for throughput; the
read path is optimized for flexibility.

For details on the binary format's structure (header, delta-compressed
samples, string and frame tables, optional zstd compression), see
[Internals: Binary Profile Format](../internals/binary-format.md).

---

## The job and stream lifecycle

The batch and streaming APIs use explicit lifecycle objects rather than
blocking calls, which gives you control over when profiling starts,
when it stops, and how you handle errors.

### Batch: `ProfileProcessJob`

`profile_process()` returns immediately with a
[`ProfileProcessJob`](reference.md#chronon.types.ProfileProcessJob). The
sampling runs in a background thread. You interact with the job through
three methods:

- **`poll()`** returns the current
  [`JobState`](reference.md#chronon.types.JobState) (`Pending`, `Running`,
  `Done`, `Failed`, `Cancelled`) without blocking.
- **`cancel()`** requests early termination. The profiler stops sampling
  and writes whatever it has collected so far.
- **`snapshot(output=None)`** captures a point-in-time snapshot of all
  data collected so far and writes it to disk, without stopping
  profiling. Returns the `Path` to the snapshot file. If `output` is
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
[`SampleRecord`](reference.md#chronon.types.SampleRecord) containing one
tick's worth of thread snapshots. The stream ends when the duration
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

`stream_self()` is the equivalent for `stream_process()`, targeting the
current process.

---

## Live data vs recorded data

The API layers return different types because they serve different
purposes, and understanding those differences helps you choose the right
API for your situation.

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

Iterating over a `Profile` yields
[`Sample`](reference.md#chronon.types.Sample) objects, each containing
[`Frame`](reference.md#chronon.types.Frame) objects. They also expose
`is_native` and carry data that live frames do not: `end_line`, `column`,
`end_column`, and `opcode`.
This information comes from the binary format's frame table, which
stores the full source position extracted from CPython's line table.

The `opcode` field deserves special mention. It is only present when
the profile was captured with `opcodes=True`, and it records the
specific bytecode instruction that was executing in each frame. Live
frames do not carry this because opcode capture adds overhead to each
sample, and the live API prioritizes speed.

The trade-off is intentional. The live API optimizes for speed and
simplicity at the point of capture. The recorded API optimizes for
richness and convenience at the point of analysis.

---

## Native stack unwinding

By default, Chronon captures Python frames only. When Python code calls
into a C extension; NumPy, OpenSSL, lxml, anything written in
C/C++/Rust; the time spent inside the extension is attributed to the
calling Python function. The C function itself is invisible.

Setting `native=True` (on
[`profile_process()`](reference.md#chronon.profile_process),
[`stream_process()`](reference.md#chronon.stream_process), or
[`Profiler`](reference.md#chronon.types.Profiler)) changes this. Chronon
captures both the Python frame chain and the native (C-level) call
stack, then merges them into a single hybrid stack. The merge works by
finding where CPython's bytecode evaluation loop appears in the native
stack and replacing those frames with the corresponding Python frames,
while preserving native frames from extensions, system libraries, and
the Python runtime itself.

This is valuable when:

- You suspect a C extension is the real bottleneck, but the Python-only
  profile just shows the wrapper function.
- You want to see which BLAS routine NumPy is calling, or which SSL
  function is slow.
- You are debugging interpreter overhead (object allocation, garbage
  collection internals, bytecode dispatch).

The trade-off is cost. Native unwinding requires briefly suspending the
target thread to read CPU registers and walk the DWARF unwind tables.
This is more intrusive than Python-only sampling, which reads memory
without stopping anything. At high sample rates, the overhead can be
significant. For pure Python performance analysis, leave `native=False`;
you get faster collection and cleaner output.

For the full story on how native unwinding works internally, see
[Internals: Native Unwinding](../internals/native-unwinding.md) and
[Internals: Hybrid Merging](../internals/hybrid-merging.md). For
practical guidance on when and how to use it, see
[Native Profiling](../guide/concepts.md#native-stack-unwinding).

---

## Opcodes and bytecode-level profiling

Setting `opcodes=True` in
[`profile_process()`](reference.md#chronon.profile_process) tells
Chronon to record the bytecode opcode executing in each frame at the
moment the sample is taken. This is the finest granularity Chronon
offers; finer than function-level, finer than line-level.

### What opcodes reveal

Every line of Python source code compiles to one or more bytecode
instructions. A line like `result = a + b * c` might compile to
`LOAD_FAST`, `LOAD_FAST`, `BINARY_OP` (multiply), `LOAD_FAST`,
`BINARY_OP` (add), `STORE_FAST`. With opcode profiling, you can see
which of those instructions is actually hot.

This is particularly interesting on Python 3.11+, where CPython's
**specializing adaptive interpreter** rewrites bytecodes at runtime.
A `BINARY_OP` that always sees integers gets specialized to
`BINARY_OP_ADD_INT`. With opcode capture, you can see which
specializations the interpreter chose, and whether a particular
operation failed to specialize (fell back to the generic path).

### Accessing opcode data

When a profile is captured with `opcodes=True`, you can access opcode
data by iterating raw samples and inspecting the `Frame.opcode` field
directly. Check `profile.has_opcodes()` before
attempting to use opcode data.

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
| `stream_process(pid)` | *(no CLI equivalent; streaming is programmatic)* |
| `Profiler(pid).sample()` | `chronon dump --pid <pid>` |
| `read_profile("out.bin")` | *(no CLI equivalent; analysis is programmatic)* |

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

- **[Tutorial](tutorial.md)**; hands-on walkthrough of the API.
- **[How-To Guides](how-to.md)**; practical recipes for common tasks.
- **[API Reference](reference.md)**; complete reference for every
  class, function, and type.
- **[Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)**; detailed guide
  to wall, CPU, GIL, and exception modes.
- **[Native Profiling](../guide/concepts.md#native-stack-unwinding)**; when and how
  to capture C extension frames.
- **[Internals: Sampling Python](../internals/sampling-python.md)**;
  how the sampling loop works under the hood.
- **[Internals: Binary Format](../internals/binary-format.md)**;
  structure of the binary profile file.

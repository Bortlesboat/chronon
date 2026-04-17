# How Chronon Works

Chronon is a **sampling profiler** for Python. It reads the internal data
structures of a running CPython process from the outside, without injecting
code, without importing modules, and without requiring the target to
cooperate. It supports CPython 3.12 through 3.15+ on Linux and macOS
(x86-64 and AArch64).

If you are looking for command usage, start with the
[User Guide](../guide/index.md). This page is a high-level overview of
Chronon's architecture. The rest of this section dives deeper into each
subsystem.

---

## The big picture

Chronon works by **reading another process's memory** to extract Python
call stacks. It never runs code inside the target. The profiler attaches
to the target, finds CPython's runtime data structures, and then
repeatedly reads them at a configurable rate to build a statistical
profile of where the program spends its time.

At a high level, the flow is:

1. Attach and locate CPython runtime metadata.
2. Repeatedly sample thread/frame state from target memory.
3. Finalize and write the selected output format.

---

## Phase 1: Attaching to the target

Before sampling can begin, Chronon must locate the Python runtime inside
the target process and understand its memory layout.

### Finding PyRuntime

CPython stores all of its global state in a struct called `_PyRuntime`.
The profiler needs to find its address in the target's memory. It does
this by reading the target's binary format (ELF on Linux, Mach-O on macOS)
and looking for a section named `PyRuntime`. If the binary links
`libpython` dynamically, it scans loaded shared libraries instead.

### Reading debug offsets

At the `PyRuntime` address, CPython (3.12+) stores a **debug offsets**
struct. This is a contract between CPython and external profilers: a
table of byte offsets that tells the profiler exactly where to find every
field it needs inside CPython's internal structures:

- Where `InterpreterState` lives relative to `PyRuntime`
- Where `ThreadState` fields are (current frame, thread ID, GIL state)
- Where frame fields are (code object pointer, previous frame pointer)
- Where code object fields are (function name, filename, linetable)

The struct starts with a magic cookie for validation and a version number.
Chronon reads the version first, then dispatches to the correct parser
for that CPython version (3.12, 3.13, 3.14, and 3.15+ each have different
layouts).

### Locating the interpreter

Using the `interpreters_head` offset, Chronon reads a pointer from
`PyRuntime` to the first `InterpreterState`. This is the root of all
thread and frame data. Every Python thread and its call stack is
reachable from here.

---

## Phase 2: Sampling

The sampling loop runs at the configured rate until the duration expires,
the target exits, or the user presses Ctrl-C.

Each iteration:

1. **Check termination.** Is the target still alive? Has the duration
   expired? Did the user press Ctrl-C?

2. **Rate limit.** If a target rate is set (e.g. `--rate 10k`), sleep
   for `1/rate` seconds since the last sample. Rate 0 means sample as
   fast as possible with no sleep.

3. **Collect a sample.** Read all thread stacks from the target (see
   below).

4. **Record.** Pass the collected stacks to a collector, which buffers
   them for later output.

### Reading a sample

To collect one sample, the profiler traverses CPython's internal linked
lists by reading memory from the target process:

```
PyRuntime
  └─ interpreters_head → InterpreterState
       └─ threads_head → ThreadState (linked list)
            ├─ native_thread_id
            ├─ status flags (GIL, CPU, GC, exception)
            └─ current_frame → InterpreterFrame
                 ├─ f_executable → PyCodeObject
                 │     ├─ co_qualname → function name
                 │     ├─ co_filename → source file path
                 │     └─ co_linetable → compressed line/column table
                 ├─ instr_ptr → current bytecode offset (→ line number)
                 └─ previous → next InterpreterFrame ...
```

Every arrow in that diagram is a pointer read from the target's address
space. On Linux this uses `process_vm_readv(2)`, a syscall that copies
memory from another process without stopping it. On macOS it uses
`mach_vm_read_overwrite()`.

Line number resolution works by combining the `instr_ptr` bytecode
offset with the code object's `co_linetable`, a compressed table that
maps bytecode ranges to source locations (line, end line, column, end
column).

### Torn stacks

Reading a thread's frame chain requires multiple memory reads: follow the
`current_frame` pointer, read it, follow `previous`, read it, and so on.
Between any two reads, the target thread continues executing and may push
or pop frames. This can produce a **torn stack**: an inconsistent snapshot
where some frames belong to the old call stack and some to the new one.

By default, Chronon reads without stopping the target (fastest, near-zero
overhead). Torn stacks are rare in practice and are counted as failed
samples. When consistency matters, `--blocking` mode suspends sampled
threads before reading and resumes them after, eliminating torn stacks at the
cost of briefly pausing the target. See
[Blocking vs Non-blocking](blocking-mode.md).

---

## Phase 3: Finalize

When sampling ends, the collector serializes all buffered samples to the
output file. Speedscope writes run records incrementally during Phase 2
and emits final JSON in Phase 3. Gecko and Flamegraph keep in-memory
structures during sampling and write their final output at the end.

---

## Profiling modes

The profiling mode controls **which threads** appear in each sample:

| Mode | Threads included | Use case |
|------|-----------------|----------|
| **Wall** (default) | All threads | Latency analysis, I/O-bound workloads |
| **CPU** | Only threads currently on a CPU core | CPU-bound profiling |
| **GIL** | Only the GIL-holding thread | GIL contention analysis |
| **All** | All threads with full status flags | When you need GIL/CPU/GC metadata per thread |
| **Exception** | Only threads with a live exception | Exception-heavy code (Python 3.15+) |

In Wall mode, every thread is sampled regardless of what it's doing. In
CPU mode, threads that are sleeping or waiting for I/O are skipped. In GIL
mode, only the single thread holding the GIL appears. This is useful for
understanding which code paths are monopolizing the GIL in multi-threaded
programs. All mode includes every thread like Wall, but also queries and
records per-thread status flags (GIL held, on CPU, in GC, etc.) that Wall
mode omits to save overhead.

---

## Detailed subsystem pages

Each page below dives into one part of the architecture:

- **[Process Lifecycle](process-lifecycle.md)** -- Startup tracing, Python runtime discovery, and process-exit monitoring across the profiler's lifetime.
- **[Sampling Python](sampling-python.md)** -- The sampling loop, thread discovery, frame walking, line number resolution, and error handling.
- **[Blocking vs Non-blocking](blocking-mode.md)** -- Torn stacks, suspension mechanics, tradeoffs, and how `--blocking` relates to `--native`.
- **[Native Stack Unwinding](native-unwinding.md)** -- Stopping the target, reading registers and stack memory, DWARF and frame pointer unwinding.
- **[Modules and Symbols](modules-and-symbols.md)** -- Mapping instruction addresses to binaries, SVMA/AVMA translation, symbol resolution.
- **[Hybrid Merging](hybrid-merging.md)** -- Stitching the Python and native call stacks into a single unified view.
- **[Local Variable Inspection](locals.md)** -- Reading `localsplus` from frames, bounded object graph rendering, type-specific value extraction.
- **[Profiling Fast](profiling-fast.md)** -- Stack chunk bulk reads, frame caching, code object caching, zero-copy frames.
- **[Binary Profile Format](binary-format.md)** -- The compact binary output format: deduplication, varint encoding, delta compression.
- **[Core Dump Analysis](core-dumps.md)** -- Post-mortem debugging of crashed Python processes from core files.
- **[Subprocess Tracking](subprocess-tracking.md)** -- Automatic discovery and profiling of child processes.

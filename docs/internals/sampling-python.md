# Sampling Python

Once Chronon has [attached to the target](process-lifecycle.md#finding-pyruntime) and located
CPython's runtime structures, it enters the sampling phase: a tight loop
that repeatedly reads the target's call stacks and records what it finds.

A "sample" is a snapshot of what every relevant thread is doing at one
instant. Chronon collects thousands of these over the course of a
profiling session, and the aggregate reveals where the program spends its
time. This page walks through what happens inside a single sample, from
thread discovery through frame walking to the final resolved stack trace.
Performance optimizations (caching, bulk reads) are covered separately in
[Profiling Fast](profiling-fast.md); this page focuses on the conceptual
pipeline.

---

## The sampling loop

The [overview](index.md) introduced the three-phase
lifecycle: attach, sample, finalize. The sampling phase is where the
profiler spends nearly all of its time.

The loop is straightforward. On each iteration, the profiler checks
whether it should stop (duration expired, target exited, user pressed
Ctrl-C), then runs one sampling pass, then passes the per-thread records
to the output collector. If a per-thread target sample rate is configured
(e.g. `--rate 1k` for 1000 samples per second per captured thread), the
profiler sleeps for the remainder of the interval between passes,
adjusted each iteration to maintain a steady rate despite variable
collection times. A rate of 0 means sample as fast as possible with no
sleep.

When subprocess tracking is enabled (`--subprocesses`), a background
thread periodically polls for new child processes spawned by the target.
On Linux this reads `/proc/<pid>/task/*/children` (falling back to
scanning `/proc` for matching parent PIDs if the kernel doesn't support
that file). On macOS it calls `proc_listchildpids()`. Each newly
discovered Python child process gets its own Chronon instance, spawned
as a subprocess of the profiler itself, with the parent's configuration
(rate, mode, format, native flag) propagated automatically. The output
file for each child is named by inserting the child's PID before the
file extension (e.g. `profile.1234.svg`). This means a single `chronon`
invocation can profile an entire process tree, with each process
producing its own output file.

The interesting part is what happens inside "collect one sample." The rest
of this page is about that.

---

## Finding threads and reading their state

Each sample begins at the `InterpreterState` that Chronon located during
[attach](process-lifecycle.md#finding-pyruntime). But a Python process can have more than one
interpreter. The sub-interpreters feature (used by some embedding
scenarios and by free-threaded Python) creates multiple independent
interpreter instances, each with its own set of threads and its own GIL.
Chronon handles this by walking the interpreter linked list: starting
from the first `InterpreterState`, it follows `next` pointers to visit
every interpreter in the process. Each interpreter is assigned a numeric
ID so that downstream tools can distinguish which threads belong to
which interpreter.

For each interpreter, the profiler reads `threads_head` to get the first
`PyThreadState`, then walks the thread linked list by following `next`
pointers. For each thread it reads the entire thread state struct in a
single cross-process memory read (a few hundred bytes), extracting the
fields it needs: the native thread ID, the `current_frame` pointer
(where the call stack starts), and various status fields. In most Python
programs there is only one interpreter and the extra loop is invisible,
but the machinery is always there.

Before walking a thread's stack, Chronon determines what the thread is
doing. This serves two purposes: it provides metadata that analysis tools
can use to visualize thread states over time, and it lets the profiler
skip threads that don't match the current profiling mode.

### GIL, CPU, and other status flags

Chronon annotates each thread with a set of status flags:

- **`HAS_GIL`**: the thread holds the Global Interpreter Lock. On Python
  3.15+ this is a field directly in the thread state. On 3.13/3.14,
  Chronon reads the `gil_holder_tstate` pointer from the interpreter
  state and compares it against each thread's address. On free-threaded
  builds (no GIL), this flag is never set; instead Chronon reads the
  thread's `status` field to check whether it is "active."
- **`ON_CPU`**: the thread is running on a CPU core (not sleeping or
  waiting for I/O). This requires asking the OS, since CPython doesn't
  track it. On Linux, Chronon reads `/proc/<pid>/task/<tid>/stat`, a
  pseudo-file that the kernel populates with per-thread scheduling
  information, and parses the third field after the command name to find
  the one-character state code. An `R` means the thread is runnable or
  actively running on a core; anything else (`S` for sleeping, `D` for
  waiting on I/O, `T` for stopped, and so on) means the thread is idle.
  On macOS, there is no `/proc` filesystem, so Chronon calls
  `proc_pidinfo` with `PROC_PIDTHREADINFO` to query the Mach thread's
  run state. A complication on macOS is that CPython stores a `pthread_t`
  identifier in the thread state, but the kernel uses a different thread
  ID for its APIs. Chronon bridges this gap by listing all kernel thread
  IDs for the process and computing a fixed offset that maps between the
  two. Because querying CPU state involves a system call for every
  thread, Chronon only does it when the profiling mode actually requires
  it (CPU mode and All mode). In Wall and GIL modes, the flag is left
  unset and the syscalls are skipped entirely.
- **`IN_GC`**: the interpreter is inside a garbage collection cycle. This
  is a global flag read from `interpreter->gc.collecting`, not a
  per-thread state. When set, all threads are marked.
- **`HAS_EXCEPTION`**: the thread has an active exception. Chronon
  checks two separate fields. The first is `current_exception`, a
  pointer to the exception object currently being raised or propagated.
  The second is `exc_state.exc_value`, which holds the exception being
  handled inside an `except` block. If either pointer is non-NULL, the
  flag is set. Not all CPython versions expose both fields through the
  debug offsets: Python 3.15+ provides both, while earlier versions may
  only provide `exc_state`. Chronon checks what the debug offsets
  support and reads whichever fields are available.
- **`GIL_REQUESTED`**: the thread is waiting to acquire the GIL.

### Profiling mode filtering

The profiling mode controls which threads appear in each sample. In
**Wall** mode (the default), every thread is included regardless of its
state, giving a complete picture of wall-clock time including I/O waits.
In **CPU** mode, only threads with `ON_CPU` set are included. In **GIL**
mode, only the GIL-holding thread appears, which is useful for
understanding which code paths monopolize the lock. **Exception** mode
includes only threads with a live exception. **All** mode includes
every thread (like Wall) but attaches the full set of status flags to
each sample for downstream analysis.

Threads that don't pass the filter are skipped entirely. Their stacks
are not read, saving the cost of frame walking.

!!! warning "Thread list safety"
    The target process is still running while Chronon reads its thread
    list. If a thread is being created or destroyed concurrently, the
    `next` pointers may be temporarily inconsistent. Chronon guards
    against infinite loops by enforcing a maximum of 4096 threads and
    detecting cycles (where a `next` pointer leads back to a thread
    already visited).

---

## Walking the call stack

For each thread that passes the filter, Chronon walks the Python call
stack. This is the core of what makes a sampling profiler work: reading
the chain of frames to discover which functions the thread is executing
and where.

### Following the frame chain

The walk starts at the address in `thread_state->current_frame`, which
points to the topmost (most recently called) `_PyInterpreterFrame`. Each
frame has a `previous` pointer that links to the caller's frame, forming
a chain from the leaf function back to the entry point. Chronon follows
this chain, reading each frame and extracting its data, until it reaches
a NULL pointer (the bottom of the stack), the thread's `base_frame`
boundary, or a [cache hit](profiling-fast.md).

The [overview](index.md) showed the structure that
Chronon traverses:

```
ThreadState
  └─ current_frame → InterpreterFrame
       ├─ f_executable → PyCodeObject
       │     ├─ co_qualname  → "process_request"
       │     ├─ co_filename  → "/app/handlers.py"
       │     └─ co_linetable → [compressed location data]
       ├─ instr_ptr → current bytecode offset
       ├─ owner → THREAD (include) / INTERPRETER (skip)
       └─ previous → InterpreterFrame
            ├─ f_executable → PyCodeObject
            │     └─ ...
            └─ previous → ... → NULL
```

Every arrow in that diagram is a pointer that Chronon reads from the
target's address space. A 30-frame stack means roughly 30 frame reads,
plus additional reads for code objects and strings. This is where the
bulk of the profiler's time goes, and why the optimizations described in
[Profiling Fast](profiling-fast.md) matter so much.

In practice, Chronon does not read each frame individually. CPython
allocates interpreter frames on **stack chunks**: contiguous blocks of
memory (typically a few kilobytes) that hold multiple frames packed
together. Because the frames within a chunk are adjacent in memory,
Chronon can copy an entire chunk in a single cross-process read and then
extract individual frames from the local copy without any further
syscalls. A typical thread's call stack spans one to three chunks, so
the number of memory reads drops from one-per-frame to one-per-chunk.
Chronon walks the chunk linked list (each chunk has a `previous` pointer
to the next older chunk) and copies each one, then looks up frame
addresses in its local copies as it follows the frame chain. The
conceptual model (follow `previous` pointers one frame at a time) is the
same; the implementation just batches the underlying reads. See
[Profiling Fast](profiling-fast.md) for the full details of this
optimization.

### Which frames to include

Not every frame on the chain represents user code. CPython tags each
frame with an **owner** field that tells the profiler what kind of frame
it is. The possible values are:

| Owner | Value | Included? | Meaning |
|-------|-------|-----------|---------|
| Thread | 0 | Yes | Normal function call on a thread's stack |
| Generator | 1 | Yes | Frame owned by a generator, coroutine, or async generator |
| Frame object | 2 | No | Held alive by a Python reference (`sys._getframe()`) |
| Interpreter | 3 | No | Internal CPython setup frame at the bottom of the stack |

Thread-owned and generator-owned frames are the two kinds that represent
real Python code. The distinction between them matters for understanding
async programs. Generator-owned frames belong to generators, coroutines,
or async generators: code that is suspended mid-execution, waiting to be
resumed. In async Python code, the call stack of a running coroutine
appears as a chain of generator-owned frames. Chronon includes them just
like thread-owned frames, because they represent code that the program
is actively executing (or is about to resume).

Interpreter-owned frames sit at the very bottom of every thread's frame
chain. CPython creates one when a thread first starts executing Python
code, as part of the interpreter's internal setup. These frames don't
correspond to any user-visible function call and are always skipped.
Finding one at the bottom of the stack is normal and expected; Chronon
does not count it as an error.

Frame-object-owned frames exist because Python code holds a reference to
the frame object (via `sys._getframe()` or by inspecting a traceback).
These frames are not actively executing on any thread and are skipped.

Chronon also skips frames whose code object pointer is NULL (the frame
is being set up and isn't ready yet), and frames whose address matches
`thread_state->gc_frame` (the garbage collector is processing them).

The walk terminates when one of three things happens: the `previous`
pointer is NULL (the true bottom of the stack), the current frame's
address matches the thread's `base_frame` (a boundary that CPython
records as the lowest valid frame for that thread), or the profiler hits
a [cached frame](profiling-fast.md) from a previous sample. When a
`base_frame` is set, Chronon uses it as a consistency check. If the walk
reaches a NULL pointer or runs out of readable memory before hitting the
expected `base_frame`, the walk is considered **incomplete**: the frame
chain was broken, likely by a concurrent modification. Incomplete walks
are rejected entirely rather than producing a partial stack trace,
because a partial stack would skew the profile by misattributing time to
the wrong functions.

### Reading code objects and strings

Each included frame points to a `PyCodeObject` via its `f_executable`
field. This is where the function's metadata lives. Chronon reads the
code object struct and extracts four things: `co_qualname` (the
function's qualified name, e.g. `MyClass.my_method`), `co_filename`
(the source file path), `co_firstlineno` (the line where the function
is defined), and `co_linetable` (a compressed table for resolving
bytecode offsets to source locations).

The function name and filename are Python `str` objects stored in the
target's memory as `PyUnicodeObject` structs. Reading one means first
reading the object header to determine the string's length and encoding,
then reading the character data and converting it to UTF-8. For compact
ASCII strings (the common case for code identifiers and file paths), the
character data sits immediately after the object header.

This is one of the most expensive parts of sampling: each new code object
requires several memory reads to extract two strings. Code objects are
cached aggressively to avoid repeating this work. See
[Profiling Fast](profiling-fast.md) for details.

### Resolving line numbers

Knowing which function a thread is in is useful, but knowing which
*line* it's executing makes the profile much more actionable. Chronon
resolves source locations by combining two pieces of data: the frame's
`instr_ptr` (the current bytecode instruction pointer) and the code
object's `co_linetable`.

The line table is a compact byte array defined by
[PEP 626](https://peps.python.org/pep-0626/). It encodes a sequence of
entries, each covering a range of bytecode instructions and mapping them
to a source position (start line, end line, start column, end column).
The entries use a variable-length encoding: short forms for the common
case (same line, small column ranges), and a long form for everything
else. Chronon scans through the table entry by entry, accumulating
bytecode offsets, until it finds the entry that covers the frame's
instruction pointer. The result is a complete source location.

!!! tip "Location caching"
    Parsing the line table is not free, especially for large functions.
    Chronon caches location lookups keyed by
    `(code_object_address, bytecode_offset)`, so repeated samples at the
    same instruction (the common case in hot loops) resolve instantly.

---

## When reads fail

Reading another process's memory while it continues running is inherently
racy. The target may push or pop frames, create or destroy threads, or
reallocate memory between any two of Chronon's reads. Chronon is designed
to handle these situations gracefully rather than crashing or producing
corrupt output.

The most common problem is a **torn stack**: an inconsistent snapshot
caused by the target modifying its frame chain between Chronon's reads.
For example, the profiler reads frame A, then follows A's `previous`
pointer, but the target has already returned from that function and the
pointer now leads somewhere invalid. The memory read fails, the sample is
counted as an error, and the profiler moves on to the next iteration.

Other transient errors include NULL code object pointers (a frame is
being set up), NULL `current_frame` (a thread has no Python frames yet),
and unmapped addresses (memory that was valid a moment ago has been
freed). All of these are treated as sample errors, counted in statistics,
and do not stop the profiler.

In practice, torn stacks are rare. At moderate sample rates they account
for well under 1% of samples and do not affect the statistical accuracy
of the profile. For workloads where even rare inconsistencies are
unacceptable, `--blocking` mode suspends the target's threads before
reading and resumes them after each sample, eliminating torn stacks
entirely at the cost of briefly pausing the target.

### Blocking mode

Blocking-mode internals and platform mechanics are documented in
[Blocking vs Non-blocking](blocking-mode.md).

In short, `--blocking` suspends sampled threads during each read to
eliminate torn-stack inconsistencies. Native unwinding (`--native`) also
uses suspension automatically for register/stack capture.

### Caches and staleness

Chronon caches aggressively to avoid redundant memory reads (see
[Profiling Fast](profiling-fast.md)), but caches can become stale when
the target's code changes. If a module is reloaded, or `exec()` compiles
new code, or a dynamic import brings in new functions, the cached code
objects may no longer be valid. CPython signals these changes through
**generation counters**: integer values stored in the interpreter state
that increment whenever something changes. Chronon reads the code object
generation counter on every sample and compares it to the value it saw
last time. If the counter has changed, the entire code object cache is
cleared and rebuilt from scratch during subsequent frame walks.

Free-threaded Python has a second generation counter for the
thread-local bytecode cache (TLBC), which changes when threads are
created or destroyed. Chronon checks this counter separately and
invalidates its TLBC cache when it changes. In practice, generation
changes are rare during steady-state profiling, so the caches stay warm
and the occasional invalidation has no noticeable impact on performance.

### Error statistics

Chronon tracks detailed error statistics during sampling, broken down by
error type (torn stacks, NULL code objects, incomplete walks, unmapped
addresses, and others). The `--show-stats` flag displays these at the
end of profiling, giving visibility into how many samples were lost and
why.

---

## Free-threaded Python

Free-threaded Python (the `--disable-gil` builds available from Python
3.13+) removes the Global Interpreter Lock, allowing true parallel
execution of Python threads. For the profiler, this is both an
opportunity and a complication. The opportunity is that free-threaded
programs can have multiple threads genuinely executing Python bytecode
at the same time, which makes profiling more important (the GIL used to
serialize everything, masking many concurrency problems). The
complication is that several assumptions baked into the standard sampling
pipeline no longer hold. Chronon adapts its behavior in several ways
when it detects a free-threaded build via the `free_threaded` flag in
the debug offsets.

### Thread activity without the GIL

In a standard GIL build, checking whether a thread is "active" is
straightforward: does it hold the GIL? In a free-threaded build there is
no GIL, so Chronon reads the thread's `status` field instead and checks
bit 4, which corresponds to CPython's `_Py_THREAD_ATTACHED` state. A
thread with this bit set is actively executing Python bytecode. A thread
without it is detached (suspended, waiting for I/O, or otherwise not
running Python code). This replaces the GIL holder check entirely: the
`HAS_GIL` status flag is repurposed to mean "thread is actively
attached" rather than "thread holds the GIL." The `GIL_REQUESTED` flag
is never set for free-threaded builds, since there is no lock to
request.

The GIL profiling mode (`--mode gil`) is not meaningful for free-threaded
programs, since there is no single thread holding a lock. CPU mode still
works normally, using the OS-level thread state to filter for threads
that are running on a CPU core.

### Pointer tagging

Free-threaded CPython uses a biased reference counting scheme where the
low two bits of certain object pointers carry ownership tags. This
affects the `f_executable` field in interpreter frames, which points to
the code object. In a standard build, this pointer can be dereferenced
directly. In a free-threaded build, Chronon must clear the low two bits
before using the address (a bitwise AND with `~0b11`). Without this
step, the code object read would land at the wrong address and fail.
This normalization is applied unconditionally to all code object
addresses during frame walking.

### Thread-local bytecode caches (TLBC)

The most significant change for profiling is how bytecode is organized.
In standard CPython, all threads share the same bytecode array for a
given code object. When Chronon reads a frame's `instr_ptr` and wants
to compute the bytecode offset (needed for line number resolution), it
simply subtracts the code object's `co_code_adaptive` address from the
instruction pointer. The result is a byte offset into the shared
bytecode, which the line table can then map to a source location.

Free-threaded Python (starting with 3.14t) changes this. To avoid data
races during bytecode specialization (where the interpreter rewrites
bytecode instructions at runtime to optimize hot paths), each thread
gets its own copy of the bytecode. These copies are stored in a
**thread-local bytecode cache (TLBC)**: an array of pointers attached
to each code object via the `co_tlbc` field. Each thread has a TLBC
index (stored in the frame's `tlbc_index` field), and the entry at that
index in the array points to that thread's private bytecode copy.

When Chronon encounters a frame in a free-threaded build, it reads the
frame's TLBC index, looks up the corresponding entry in the code
object's `co_tlbc` array, and uses that pointer as the bytecode base
address. The offset computation becomes `instr_ptr - co_tlbc[tlbc_index]`
instead of the usual `instr_ptr - co_code_adaptive`. If the TLBC lookup
fails (for instance, because the array entry is NULL, meaning the thread
hasn't used this code object yet), Chronon falls back to the shared
`co_code_adaptive` address.

The TLBC array itself is read from the target's memory: first a size
word (how many slots the array has), then the array of pointers. Because
reading this array for every frame would be expensive, Chronon caches it.
The cache is invalidated when the interpreter's TLBC generation counter
changes, which happens when threads are created or destroyed (since
thread indices can be reused after a thread exits). See
[Profiling Fast](profiling-fast.md) for details on TLBC caching.

!!! note "Version differences"
    Not all free-threaded builds have TLBC. Python 3.13t has
    free-threaded execution (no GIL, `status.active` detection, pointer
    tagging) but does **not** have thread-local bytecode caches. TLBC
    was introduced in Python 3.14t. On 3.13t, Chronon uses the shared
    bytecode for offset computation, just like a standard GIL build.

---

## Putting it all together

After walking every thread's frame chain and resolving each frame's
function name, filename, and line number, Chronon has a complete sample:
a set of annotated stack traces, one per thread, with status flags and a
timestamp. The output might look like this:

```
Thread 140234 [HAS_GIL, ON_CPU]
  validate_input     /app/validators.py:42
  process_request    /app/handlers.py:118
  handle_connection  /app/server.py:67
  main               /app/server.py:12

Thread 140235 [GIL_REQUESTED]
  acquire_lock       /app/pool.py:33
  get_connection     /app/pool.py:89
  process_request    /app/handlers.py:105
  handle_connection  /app/server.py:67
  main               /app/server.py:12
```

This sample is passed to the output collector
([binary format](binary-format.md), flamegraph, Gecko, or Speedscope),
which buffers or streams it to disk. Then the profiler sleeps until the
next interval and does it all again.

The entire process happens thousands of times per second. A single sample
at moderate stack depths (20-30 frames) involves dozens of cross-process
memory reads. At 10,000 Hz the profiler has 100 microseconds per sample,
which leaves very little room for waste. The techniques that make this
possible (bulk memory reads, multi-level caching, cooperative frame
markers) are covered in [Profiling Fast](profiling-fast.md).

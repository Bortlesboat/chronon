# Process Lifecycle

When you run `chronon run ./script.py`, the profiler doesn't just start
sampling immediately. The command might invoke `/usr/bin/env`, which
execs into `python3`, which might be a symlink to `python3.13`. Each
exec replaces the entire address space. The profiler has to figure out
*when* the child becomes Python, *where* Python's runtime data
structures live in memory, and then -- once sampling is running -- *when*
the target dies. Getting any of these wrong means either missing samples,
reading garbage, or spinning on a dead process.

This page follows the target process through its entire lifecycle: from
spawn, through Python runtime discovery, to the
exit detection that cleanly terminates the profiling session. When the
target is already running (`chronon run --pid`), the startup phase is skipped
and the profiler begins with runtime discovery.

---

## Startup polling

Chronon spawns the command and then keeps asking the same question until it
gets an answer: is this Python yet? There is no ptrace handshake, and nothing
is watching for `exec`.

That sounds cruder than the alternative, and it is the reason it works. A
wrapper might `exec` its way through three binaries before landing on the
interpreter. It might also never `exec` at all, and instead load an embedded
interpreter into the image it already has. Waiting for an `exec` notification
handles the first shape and misses the second entirely. Asking the current
image what it contains handles both, because the question does not care how
that image got there.

Everything that does not depend on the target is built before the spawn: the
unwinder configuration, the startup context, the deadline. That keeps the gap
between the child starting and Chronon attaching as small as it can be, but it
does not close it. The child runs free for the whole of discovery. A script
that does its interesting work in the first few milliseconds can be finished
before the first sample lands.

Two flags need a note. `--startup-method` no longer appears in `--help`, but it
still parses, old `poll` and `trace-exec` values included, so existing command
lines keep working. It does nothing. `--native-only` skips Python discovery and
attaches straight through the native path.

## The startup probe loop

The shared loop attempts to locate `_PyRuntime`, validate its debug offsets,
and discover an interpreter. Failed attempts retry after a nominal 1 ms
sleep, unless the process exits or the startup deadline expires. Probe work
and scheduling add to that interval. Once discovery succeeds, Chronon
initializes the unwinder and enters the profiling session.

For non-Python wrappers, the loop also checks direct children at most once
every 10 ms. A single observed Python child is tried immediately; multiple
current candidates are ambiguous. Selection does not wait for possible future
siblings. A child that disappears during discovery is skipped while the root
remains alive.

### Timeouts

`--startup-timeout` defaults to 500 ms. One absolute deadline bounds the
readiness loop; exec transitions never restart it. There is no initial trace
handshake or trace-detachment timeout. Child cleanup still runs on failure.

### Failure behavior

If Python never becomes discoverable, Chronon reports the startup failure
and cleans up the spawned target. `--native` still requires Python; use
`--native-only` for processes without a Python runtime.

---

## Reading another process's memory

The most fundamental capability Chronon needs is the ability to read
memory that belongs to another process. This sounds simple, but modern
operating systems are specifically designed to prevent it.

Every process has its own **virtual address space**, an isolated view of
memory provided by the kernel. When Python allocates a dictionary or
pushes a stack frame, that data lives at an address that only makes sense
inside that process. Another process cannot simply dereference the same
pointer: the address either maps to something completely different in its
own address space, or to nothing at all. This isolation is a cornerstone
of operating system security and stability. A bug in one process cannot
corrupt another's memory.

A profiler that runs outside the target must use special operating system
facilities to bridge this gap. These facilities exist because there are
legitimate reasons to inspect another process: debuggers, profilers, and
system monitoring tools all need them. The profiler says "read 64 bytes at
address `0x7f3a00012000` in process 1234" and the kernel copies those bytes
into the profiler's own memory. Crucially, this does not require stopping
the target. The target continues running while the read happens.

On Linux, the primary mechanism is the `process_vm_readv(2)` syscall, a
single kernel call that copies a region of memory from the target into a
local buffer. This is the fastest option: it uses a dedicated
cross-process copy path, with no context switch into the target and no
signals sent. If this syscall is unavailable
(`ENOSYS`, typically older kernels), Chronon falls back to reading
from `/proc/<pid>/mem`, a pseudo-file that exposes the target's address
space as a seekable byte stream. The fallback works identically from
Chronon's perspective but is slower due to the procfs access path. Chronon
uses positional reads so each request remains one syscall. This fallback
is automatic and permanent for the session once triggered. Set
`CHRONON_MEMORY_READER=proc-mem` to select `/proc/<pid>/mem` explicitly.

On macOS, the equivalent is `mach_vm_read_overwrite()`, a Mach kernel call
that reads from another task's address space. macOS uses the Mach
microkernel under the hood, so process access is mediated through **Mach
task ports**, which are handles that grant control over a process. Chronon
obtains the target's task port via `task_for_pid()` and uses it for all
subsequent memory reads.

!!! warning "Permissions"
    Both mechanisms require elevated privileges.

    **Linux:** The caller needs `CAP_SYS_PTRACE` or root. The kernel's
    Yama security module can further restrict access. If
    `/proc/sys/kernel/yama/ptrace_scope` is set to 1 or higher, only a
    parent process or root can read another process's memory. In
    containers, the `SYS_PTRACE` capability must be explicitly granted
    (e.g. `--cap-add=SYS_PTRACE` in Docker).

    **macOS:** The caller needs root or an appropriate debugger
    entitlement (for example, `com.apple.security.cs.debugger`).

This read-without-stopping behavior is a deliberate design choice.
Chronon is a sampling profiler, not a debugger. It collects statistical
snapshots of call stacks and tolerates the occasional inconsistent read
(a "torn stack") rather than pausing the target on every sample. The
trade-off is worth it: the target runs at full speed with no interruptions,
and the rare torn stack is simply discarded as a failed sample. See
[Blocking vs Non-blocking](blocking-mode.md) for the suspension mode
that eliminates torn stacks when consistency matters.

Everything that follows (finding the runtime, parsing offsets, walking
frame chains) is built on top of this single primitive: the ability to
read arbitrary bytes from the target's address space. Every pointer
Chronon follows, every struct it inspects, every function name it extracts
is ultimately just a sequence of these cross-process memory reads.

---

## Finding PyRuntime

Now that Chronon can read the target's memory, it needs to know *where*
to read. The profiler's goal is to find CPython's call stacks, but call
stacks are deeply nested inside CPython's runtime state. The entry point
to all of it is a single struct called **`_PyRuntime`**.

`_PyRuntime` is CPython's master control block. It holds pointers to every
interpreter instance, which in turn hold pointers to every thread, which
hold pointers to every frame on the call stack. If the profiler can find
`_PyRuntime`, it can reach everything else by following pointers. So the
first task during attach is to find this struct's address in the target's
memory.

### Sections and ASLR

To understand how the profiler locates `_PyRuntime`, it helps to know a
little about how executables are organized on disk.

Executables on Linux (ELF format) and macOS (Mach-O format) are divided
into named **sections**, which are regions of data with specific purposes.
For example, `.text` holds executable machine code, `.data` holds
initialized global variables, and `.rodata` holds read-only constants.
These sections are defined when the program is compiled and linked, and
the operating system's loader maps them into memory when the program
starts.

CPython takes advantage of this by defining its own custom section named
**`.PyRuntime`** that contains the runtime state struct. This means the
profiler doesn't need to search through all of the target's memory. It
just needs to find this specific section.

!!! info "The section name"
    The ELF section is `.PyRuntime` (with a leading dot, following ELF
    naming convention). Chronon strips the dot when searching, so both
    `.PyRuntime` and `PyRuntime` are matched.

The complication is **ASLR** (Address Space Layout Randomization). As a
security measure, the OS loads each binary at a random base address every
time it starts. This means that while the `.PyRuntime` section's position
*within the file* is fixed (determined at compile time), its actual
address *in memory* changes on every run. The profiler cannot just look up
the section offset in the ELF or Mach-O headers and use that directly. It
must combine the on-disk offset with the binary's actual load address in
the running process to compute where `PyRuntime` ended up this time.

!!! info "Static vs. dynamic linking"
    Python can be built as a single statically-linked executable, or as a
    thin launcher that links against a shared library (`libpython3.so` on
    Linux, `Python.framework` on macOS). In the static case, `.PyRuntime`
    is in the main executable. In the dynamic case, it's in the shared
    library. Chronon handles both by searching all loaded binaries whose
    filename contains `"python"`.

### On Linux

The search works by cross-referencing two sources of information: the
target's memory map (which shows what's loaded and where) and the on-disk
binary files (which describe the internal layout of each loaded library).

1. **Read the memory map.** The kernel exposes `/proc/<pid>/maps`, a text
   file that lists every memory mapping in the target process: the address
   range, permissions, and the path of the backing file. Each line looks
   like:

    ```
    7f3a0e200000-7f3a0e400000 r-xp 00000000 08:01 1234  /usr/lib/libpython3.12.so.1.0
    ```

    This tells the profiler which files are loaded and at what addresses.

2. **Filter for Python binaries.** Skip kernel pseudo-mappings (`[heap]`,
   `[stack]`, `[vdso]`), which are anonymous regions with no backing
   file. For each remaining mapping whose **basename** contains
   `"python"`, open the on-disk ELF file and search its section headers
   for `.PyRuntime`.

3. **Compute the runtime address.** When the section is found, compute
   the ASLR-adjusted address by combining the section's address from the
   ELF file, the first `PT_LOAD` segment's virtual address, and the
   mapping's start address in the process. The result is the actual
   address of `_PyRuntime` in the target's memory right now.

4. **Return on the first match.** For dynamically linked Python, the main
   `python3` binary won't have a `.PyRuntime` section because it's just a
   thin launcher that calls into the shared library. The search continues
   to `libpython3.so`, which contains the actual runtime and does have
   the section.

### On macOS

The macOS search follows the same logic but uses different OS APIs, since
macOS does not expose `/proc` like Linux does.

1. **Obtain a task port.** Get a Mach task port for the target process via
   `task_for_pid()`. This handle is needed for all subsequent Mach kernel
   calls.

2. **Enumerate memory regions.** Walk the target's virtual memory regions
   using `mach_vm_region()`. For each readable+executable region, get the
   backing file path via `proc_regionfilename()`.

3. **Search for the section.** For files whose name starts with
   `"libpython"`, `"python"`, or `"Python"`, open the Mach-O binary
   (selecting the correct architecture slice from fat/universal binaries)
   and search for a `PyRuntime` section.

4. **Compute the runtime address.** Compute the ASLR-adjusted address
   using the first segment's virtual address as the base, just as on
   Linux.

---

## Reading the debug offsets

Once the profiler has the `PyRuntime` address, it can start reading the
data there. The very first thing it finds is a data structure that CPython
places at the start of `PyRuntime` specifically for external tools: the
**debug offsets**.

CPython's internal structs (`PyInterpreterState`, `PyThreadState`,
`_PyInterpreterFrame`, `PyCodeObject`) change layout between versions.
Fields move, new fields are added, struct sizes grow. A profiler that
hardcoded these layouts would break on every CPython release, requiring
constant updates to match each new version.

The debug offsets solve this problem elegantly. They are a table of byte
offsets that CPython embeds at the start of `PyRuntime`, telling external
tools exactly where every field is within each internal struct. Instead of
the profiler needing to know that "the `current_frame` field is at byte
offset 56 in Python 3.13 but byte offset 64 in Python 3.14", CPython
itself publishes these offsets at runtime. The profiler reads this table
once during attach and uses it for all subsequent memory reads.

This is the same protocol described in CPython's
[remote debugging documentation](https://docs.python.org/3/howto/remote_debugging.html),
which was designed precisely to enable tools like Chronon.

### Validation

Before trusting the data at the `PyRuntime` address, the profiler needs
to verify that it's actually looking at a supported Python process.

The debug offsets struct begins with an 8-byte magic cookie: the ASCII
string **`xdebugpy`**. The profiler reads these bytes first and checks
them. If they don't match, the target is either not a Python process or is
too old to support external profiling (the debug offsets were introduced
in Python 3.12).

After the cookie comes a packed version number that encodes the major,
minor, and micro version along with the release level (alpha, beta,
release candidate, or final). The profiler extracts the minor version to
determine which struct layout to use, since the debug offsets have grown
across Python releases as new fields were added.

!!! tip "Version-specific layouts"
    Each CPython version has a slightly different debug offsets struct, as
    new capabilities are added over time. Chronon parses the
    version-specific layout and converts it to an internal canonical
    format, so the rest of the profiler doesn't need to worry about
    version differences.

    | Version | Notes |
    |---------|-------|
    | 3.12 | Patched fork only. Debug offsets at a fixed byte offset from `PyRuntime`, not at offset 0. Uses a 9-byte cookie field (first 8 checked) and backports code-object generation tracking. |
    | 3.13 | First standard version with debug offsets at offset 0. |
    | 3.14 | Adds GIL state tracking, code object generation counters, generator support. |
    | 3.15 | Canonical format. Adds per-thread GIL flags, exception state, GC frame tracking. |

    The profiler tries offset 0 first. If the cookie is not valid there,
    it falls back to the 3.12 location.

After parsing, Chronon validates that CPython's reported struct sizes
don't exceed its internal read buffers. This is a safety check that
catches mismatches between the profiler and an unexpected CPython build
before they cause out-of-bounds reads.

### What's in the table

The debug offsets contain byte offsets for every internal CPython struct
the profiler needs to traverse. Think of it as a map: "to find field X
in struct Y, read at byte offset Z from the start of Y." Here are the
groups most important for profiling:

**RuntimeState** describes how to navigate `_PyRuntimeState`, the
top-level struct:

- `interpreters_head` - pointer to the first interpreter
- `finalizing` - whether the runtime is shutting down

**InterpreterState** describes the fields of a `PyInterpreterState`,
which represents one Python interpreter instance:

- `threads_head` - head of the thread linked list
- `ceval_gil` / `gil_runtime_state` - GIL state (who holds it, who's
  waiting)
- `gc` - garbage collection state (whether collection is in progress)

**ThreadState** describes the fields of a `PyThreadState`, which
represents one Python thread:

- `current_frame` - the topmost frame on this thread's call stack
- `native_thread_id` - the OS-level thread ID
- `prev` / `next` - linked list pointers for walking all threads
- `status`, `holds_gil`, `gil_requested` - execution state flags
- `current_exception` - active exception, if any

**InterpreterFrame** describes the fields of `_PyInterpreterFrame`, which
represents one frame on the call stack (i.e. one active function call):

- `executable` - pointer to the `PyCodeObject` being executed
- `previous` - pointer to the caller's frame (the link Chronon follows
  to walk the stack)
- `instr_ptr` - the current bytecode instruction pointer (used for line
  number resolution)

**CodeObject** describes the metadata for a Python function
(`PyCodeObject`):

- `qualname` - the function's qualified name (a Python string object)
- `filename` - the source file path (a Python string object)
- `linetable` - compressed bytecode-to-source-location mapping
- `firstlineno` - the first line number of the function

**UnicodeObject** describes the layout of Python string objects
(`PyUnicodeObject`):

- `state`, `length`, `asciiobject_size` - needed to read function names
  and filenames from the target's memory

The debug offsets also include layouts for additional Python types (tuples,
dicts, lists, bytes, floats, ints, sets), generator/coroutine objects, and
garbage collection internals. These support features beyond basic stack
sampling, such as inspecting object state or tracking GC-aware frame
ownership.

There is also a `free_threaded` flag that indicates whether the target is a
free-threaded (no-GIL) Python build. Chronon uses this to adjust its
thread-local bytecode cache handling and interpreter traversal strategy,
since free-threaded Python organizes some internal data structures
differently.

---

## Locating the interpreter

With the debug offsets parsed, the profiler has everything it needs to
navigate CPython's data structures. It knows the exact byte offset of
every field in every struct. Now it puts that knowledge to use.

The first pointer it follows is `interpreters_head`, the starting point
for all interpreter data. The profiler reads the pointer value at:

```
PyRuntime_address + debug_offsets.runtime_state.interpreters_head
```

This yields the address of the first `PyInterpreterState`, a struct that
represents an isolated Python interpreter instance. Most Python programs
have exactly one interpreter, but the sub-interpreters feature (and
free-threaded Python) can create multiple. Chronon discovers all of them
by following the linked list.

From the interpreter state, the profiler can reach everything it needs for
sampling:

- **All threads** via `threads_head`, which points to the head of a
  linked list of `PyThreadState` structs. The profiler walks this list
  (following `next` pointers) to discover every Python thread. Each thread
  state contains the thread's current call stack, its OS-level thread ID,
  and status flags that indicate whether the thread is running, waiting,
  or holding the GIL.
- **GIL state** via the `ceval_gil` offset, to determine which thread
  holds the GIL and whether other threads are waiting for it. This
  information powers the GIL profiling mode.
- **GC state** via `gc`, to detect when the interpreter is inside a
  garbage collection cycle. Knowing this lets Chronon annotate samples
  that were taken during GC, so users can see how much time garbage
  collection consumes.

At this point the profiler is fully attached. It knows where `PyRuntime`
is, it has the debug offsets to navigate every struct layout, and it has
the interpreter state address. The attach phase is complete and sampling
can begin.

!!! note "Core dump analysis"
    Attaching to a **live** process and analyzing a **core dump** follow
    the same conceptual path (find `PyRuntime`, read debug offsets,
    locate the interpreter) but use different mechanisms for memory reads.
    See [Core Dump Analysis](core-dumps.md) for the differences.

---

## Detecting process exit

Once the profiler enters the sampling loop, it needs to know promptly
when the target dies — both to stop wasting effort on a dead process
and to avoid mistaking exit-related errors (`ESRCH` from a vanished PID)
for transient sampling failures that should be retried.

The difficulty is that not every memory read error means the process is
gone. A transient `/proc` failure, a thread exiting while the process
continues, or a momentary permission change can all produce the same
error codes as genuine process death. Polling `/proc/<pid>` is fragile
too: the directory is removed at reap time (not exit time), zombies keep
their entries, and rapid PID recycling means a `/proc` entry might
belong to a different process entirely.

Chronon solves this with **authoritative OS-level exit watchers** that
ask the kernel directly: "has this specific process exited?"

**On Linux**, the mechanism is `pidfd_open(2)` (available since Linux
5.3), which returns a file descriptor referring to a specific process.
Unlike a PID, a pidfd is immune to PID recycling: it refers to the exact
process that was alive when the fd was created. The profiler polls this
fd with a zero-timeout `poll(2)` call on each sampling iteration. When
the process exits, the kernel makes the pidfd readable (`POLLIN` /
`POLLHUP`), and the poll returns immediately. While the process is alive,
the poll returns zero events. Once exit is observed, the watcher latches
into the exited state and never issues another syscall.

**On macOS**, the equivalent mechanism is **kqueue** with `EVFILT_PROC`
and the `NOTE_EXIT` filter flag. The profiler creates a kqueue at session
start, registers the target PID for exit notifications, and polls with a
zero-timeout `kevent` call on each iteration. When `NOTE_EXIT` fires, the
process has exited. The macOS watcher uses the same latching pattern as
Linux.

!!! info "Graceful fallback"
    If the authoritative watcher cannot be created (older kernel,
    permission denied, process already gone), the profiler falls back to
    direct liveness checks. On Linux, it reads
    `/proc/<pid>/task/<pid>/stat` and checks the process state character:
    `Z` (zombie), `X` (dead), and `x` (dead, older kernels) indicate the
    process is no longer viable. On macOS, it uses `kill(pid, 0)`. These
    checks are less precise (fooled by zombies, PID recycling) but
    provide a reasonable safety net. If the authoritative watcher fails
    mid-session (`POLLERR`, `POLLNVAL`), it is discarded and the fallback
    takes over for the remainder of the run.

The profiler combines both mechanisms in a **two-tier confirmation
pattern**: poll the authoritative watcher first, then fall back to the
direct liveness check. The confirmation also records which mechanism
detected the exit for diagnostic logging.

The sampling loop triggers exit confirmation in three situations:

- **After a sampling error.** When a sample attempt fails with an error
  that looks like process exit (`ESRCH`, `ENOENT`), the loop runs the
  two-tier check before stopping. This prevents a single transient error
  from ending the session prematurely.

- **After an empty thread iteration.** A live Python process always has
  at least one thread. An empty thread list is a strong signal that the
  process is gone, so the loop confirms immediately.

- **Periodically.** Even when sampling succeeds, the loop runs an exit
  probe every 100 ms. This catches cases where the process exits cleanly
  but its memory remains readable for a brief window. The periodic probe
  is rate-limited to avoid turning every sampling iteration into a
  syscall.

---

## Detecting exec transitions

Separate from exit detection, the profiler monitors whether the target
process **replaces its image** via `exec(2)` while sampling is running.
An exec replaces the entire address space: all cached pointers (the
`_PyRuntime` address, debug offsets, interpreter state) become invalid.
Continuing to sample after an exec would read garbage from the new
process image.

Exec-transition detection uses a **process image identity**: a snapshot
of the target's executable path and an exec marker that changes on each
exec. The profiler captures this identity at session start and
periodically re-reads it during sampling (every 100 ms, rate-limited).

**On Linux**, the preferred exec marker is the `AT_RANDOM` auxv cookie:
16 bytes of random data the kernel generates fresh on every exec, read
via `/proc/<pid>/auxv`. If the auxv is unreadable, Chronon falls back
to the executable's base mapping address from `/proc/<pid>/maps` (which
changes due to ASLR on most execs, but is not guaranteed unique on
systems with low ASLR entropy). The executable path comes from
`/proc/<pid>/exe`, with the ` (deleted)` suffix stripped to avoid
spurious changes during exec transitions.

**On macOS**, the exec marker is the executable's base address from the
Mach-O image list, which changes due to ASLR on each exec.

When an exec is detected, `--native-only` mode logs the transition and
continues (native-only profiling does not depend on Python-specific
addresses). All other modes report an error and stop, because the cached
Python runtime addresses are now invalid.

!!! tip "Exec markers beyond sampling"
    The process image identity mechanism is also used during
    [subprocess tracking](subprocess-tracking.md), where the profiler
    monitors child processes that it did not spawn and therefore cannot
    trace via ptrace from birth.

---

## Summary

The profiler's view of the target moves through four stages: spawn and
readiness polling, runtime discovery, sampling, and exit detection.
The whole lifecycle looks like this:

```mermaid
flowchart TD
    A["chronon run / chronon run --pid"] --> B{"Spawned by<br/>Chronon?"}
    B -->|Yes| C["Poll for Python<br/>until ready or timeout"]
    B -->|No| D["Skip startup;<br/>attach directly"]
    C --> E["Find _PyRuntime in<br/>memory mappings"]
    D --> E
    E --> F["Read debug offsets,<br/>validate cookie + version"]
    F --> G["Follow interpreters_head<br/>to InterpreterState"]
    G --> H["Sampling loop"]
    H --> I{"Exit or exec<br/>detected?"}
    I -->|exit| J["Stop sampling"]
    I -->|exec, --native-only| H
    I -->|exec, other modes| J
    I -->|neither| H
```

### Platform comparison

| Capability | Linux | macOS |
|------------|-------|-------|
| Startup readiness | Runtime polling | Runtime polling |
| Memory reads | `process_vm_readv(2)` (fallback `/proc/<pid>/mem`) | `mach_vm_read_overwrite()` via task port |
| Memory map | `/proc/<pid>/maps` | `mach_vm_region()` + `proc_regionfilename()` |
| Process exit watcher | `pidfd_open` + `poll` | kqueue `EVFILT_PROC` + `NOTE_EXIT` |
| Liveness fallback | `/proc/<pid>/task/<pid>/stat` | `kill(pid, 0)` |
| Exec marker | `AT_RANDOM` auxv cookie (fallback exec base) | Mach-O image base |

### Ptrace across the lifecycle

Linux uses ptrace during sampling for thread suspension and register reads.
Startup polling establishes no tracing relationship that needs to be handed
off to the sampler.

See [Blocking vs Non-blocking](blocking-mode.md) and
[Native Stack Unwinding](native-unwinding.md) for how sampling-time
ptrace works.

---

## See also

- [Sampling Python](sampling-python.md)
- [Blocking vs Non-blocking](blocking-mode.md)
- [Native Stack Unwinding](native-unwinding.md)
- [Subprocess Tracking](subprocess-tracking.md)
- [Core Dump Analysis](core-dumps.md)

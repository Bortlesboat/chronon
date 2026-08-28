# Profiling Fast

Chronon reads another process's memory to collect Python stack traces.
Every memory read is a syscall - `process_vm_readv(2)` on Linux,
`mach_vm_read_overwrite()` on macOS - and each syscall costs roughly
**1 microsecond**. A single stack trace with 50 frames needs at least
50 frame reads plus code object reads, line table reads, and string
reads. Without optimization, that's 250+ syscalls taking 250+ μs per
sample, capping throughput at roughly 4,000 samples/sec.

With the optimizations described on this page, Chronon achieves
**almost 1M samples/sec** - fast enough to profile high-frequency
production workloads with sub-millisecond granularity.

This page explains every optimization layer, from bottom to top.
For the user-facing impact of these mechanics, see
[Guide: Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state).

Chronon uses several independent optimizations while unwinding Python:

| Mechanism | Reused across samples | Work avoided |
| --- | --- | --- |
| Stack-chunk copy | No | Per-frame remote reads within one walk |
| Frame cache | Per Python thread state | Walking and rebuilding unchanged callers |
| Code-object cache | Per code-object address/generation | Parsing metadata for frames that were walked |
| Location cache | Per code object and bytecode offset | Re-decoding compressed line tables |
| TLBC cache | Per code object and TLBC generation | Finding free-threaded bytecode copies |
| String interner | Session-wide | Duplicate function-name and filename allocations |

---

## Stack chunks

Python frames are allocated in a per-thread **data stack** - a linked
list of large contiguous memory regions called **stack chunks**. Each
chunk is a separate heap allocation. Frames within a chunk are packed
contiguously; the `previous` pointer on each frame points to the caller,
which may be in the same chunk or in the previous one.

The naive approach walks the frame chain one frame at a time - one
syscall per frame. For 5 frames across two chunks, that's 5 separate
remote reads:

```
    Target process memory              Profiler (local)
    ──────────────────────             ────────────────

    ┌─── Stack Chunk 1 ────┐
    │  frame A             │ ──read──▶  frame A     (1 syscall)
    │  frame B             │ ──read──▶  frame B     (1 syscall)
    │  frame C             │ ──read──▶  frame C     (1 syscall)
    └──────────────────────┘
           │ previous
    ┌─── Stack Chunk 0 ────┐
    │  frame D             │ ──read──▶  frame D     (1 syscall)
    │  frame E             │ ──read──▶  frame E     (1 syscall)
    └──────────────────────┘
                                        Total: 5 syscalls
```

Instead of reading frames one by one, Chronon **bulk-copies entire stack
chunks** to local memory with a single syscall per chunk. Once the chunk
data is local, frame walking becomes ordinary pointer arithmetic against
a local buffer - no more syscalls:

```
  Target process              Profiler (local)
  ────────────────             ────────────────

  ┌── Stack Chunk 1 ───┐       ┌── Local Copy 1 ───┐
  │  frame A           │       │  frame A          │
  │  frame B           │ ═════▶│  frame B          │
  │  frame C           │       │  frame C          │
  └────────────────────┘       └───────────────────┘
        │ previous              1 syscall
  ┌── Stack Chunk 0 ───┐       ┌── Local Copy 0 ───┐
  │  frame D           │ ═════▶│  frame D          │
  │  frame E           │       │  frame E          │
  └────────────────────┘       └───────────────────┘
                                1 syscall
```

**2 syscalls** for 5 frames. Frame walking within the local copies is
just pointer math - free.

The process starts by reading the `datastack_chunk` pointer from the
thread state, then copying the chunk at a default size. It extracts the
actual size from the chunk's metadata header and, if it differs from
the default, re-reads with the correct size. It then follows the
`previous` pointer in the chunk header to the next chunk and repeats
until `previous` is NULL. Once all chunks are local, locating a given
frame is just calculating which chunk's payload range contains its
address and parsing the frame data directly from the local buffer.

Corrupted remote memory could cause runaway reads, so Chronon enforces
safety limits: a maximum chunk size of 64 MB, a maximum of 1024 chunks
per thread, and cycle detection that stops the walk if a chunk's
`previous` pointer points back to itself.

---

## The frame cache

Most samples find threads in the same call stack as the previous sample.
A thread blocked on `socket.recv()`, waiting for a database query, or
spinning in a tight computation loop will have an identical stack for
thousands of consecutive samples. At 1000 Hz, a function that takes
100 ms to complete is sampled ~100 times with the exact same stack
trace. Reading 50 frames from remote memory each time is pure waste.

Caching the last stack per thread is the obvious idea, but detecting
*what changed* is the hard part. The target is a live process - functions call and return between samples and the profiler gets no
notification. You might think: just remember the top frame's address
and compare it next time. If it matches, the stack hasn't changed.
But that only catches the trivial case. Consider what happens when
three functions return and two new ones are called between samples:
the top frame address is completely different, yet most of the stack
underneath is exactly the same. To find where the old and new stacks
overlap, you'd have to walk the entire chain again - which is the
very work you're trying to avoid. What you really need is a way to
know, from a single cheap read, **where the unchanged part of the
stack begins**. And that's not something the profiler can figure out
alone. It requires the target to cooperate.

This is one of the rare places where Chronon doesn't just *read* the
target's memory - it **writes** to it. The mechanism is a frame address and
sequence counter in each thread's state, called `last_profiled_frame` and
`last_profiled_frame_seq`. Together they work like a bookmark left between
the pages of a book. The surrounding sampling flow is described in
[Sampling Python](sampling-python.md).

Here's the protocol. On the first sample Chronon writes the thread's top
frame to `tstate->last_profiled_frame`. On later samples, when the top has
changed, it writes the new top **before reading that frame or copying the
stack chunks**. This ordering ensures CPython cannot return through the new
top in the gap between Chronon's stack read and bookmark write.

When the profiler lets the process continue, functions return and new
functions are called. CPython's eval loop is aware of the bookmark: every
time a frame is popped off the stack, CPython checks whether the frame being
popped is the one the bookmark points to. If it is, CPython moves the
bookmark down to the parent frame - the frame that called the one being
destroyed. On ordinary eval-loop returns this keeps the bookmark on a live
caller. Some generator and entry-shim transitions can temporarily leave it on
a frame that is no longer usable, which is why Chronon treats the bookmark as
a candidate boundary and validates it against live frame data before reuse.

```
    After sampling        qux() returns         baz() returns
    ──────────────        ─────────────         ─────────────

    main()                main()                main()
    foo()                 foo()                 foo()
    bar()                 bar()                 bar()  ◄ bookmark
    baz()                 baz()  ◄ bookmark
    qux()  ◄ bookmark
                          bookmark was on qux   bookmark was on baz
                          → CPython moves it    → CPython moves it
                            to baz()              to bar()
```

The bookmark slides down automatically as frames pop. When the profiler
comes back for the next sample, it finds the bookmark sitting on
`bar()` - the deepest frame that was on the stack both then and now.

Each pop that advances the bookmark also increments
`last_profiled_frame_seq`. The sequence distinguishes the original frame from
a later frame that happens to reuse the same address.

When no profiler is attached, the pointer is NULL. CPython sees NULL,
skips the check, and the mechanism costs nothing - zero overhead for
unprofiled processes.

On the next sample, Chronon reads back `current_frame` and the bookmark pair.
Comparing the bookmark address and sequence with the cached slot selects one
of three paths.

### Unchanged-top fast path

`current_frame == last_profiled_frame` and the sequence still matches the
cached slot. The stack has not popped past the bookmarked top frame, so its
cached callers are candidates for reuse. If functions return and new calls
reuse the same address, the changed sequence prevents a false match.

```
    Sample N (cached)            Sample N+1 (current)
    ─────────────────            ────────────────────

    main()  @ 0x5000             main()  @ 0x5000
    foo()   @ 0x4000             foo()   @ 0x4000
    bar()   @ 0x3000             bar()   @ 0x3000
    baz()   @ 0x2000             baz()   @ 0x2000
    qux()   @ 0x1000  ◄ bookmark qux()   @ 0x1000  ◄ current_frame
```

The bookmark matches the current frame. When the ordered initial prefetch
captured fresh `qux()` bytes and the later thread-state snapshot still names
that frame, no dedicated bookmark read or stack-chunk copy is needed. If that
optional prefetch was unavailable, Chronon rereads the bookmark and top before
accepting the tail. Either way, `qux()` is parsed fresh because it may have
advanced to another line; only its callers come from the cache.

### Changed-top reuse

`last_profiled_frame` does not match the current top, but Chronon finds it in
the old cached address list and the sequence advanced by the expected number
of real frame pops. Chronon bookmarks the new top before reading it, walks
through the old bookmark, and validates the fresh/cached boundary.

```
    Sample N (cached)            Sample N+1 (current)
    ─────────────────            ────────────────────

    main()  @ 0x5000             main()  @ 0x5000  ┐
    foo()   @ 0x4000             foo()   @ 0x4000  ┘ from cache
    bar()   @ 0x3000  ◄ bookmark bar()   @ 0x3000    ◄ reread bookmark
                                 new1()  @ 0x2000  ┐
                                 new2()  @ 0x1000  ┘ read from memory
```

The bookmark is found deeper in the old stack. Chronon reads `new2`, `new1`,
and `bar` from memory, then reuses `foo` and `main` from the cache.

There's a subtlety here: `bar()` itself is **not** reused from cache
even though it appears in both samples. Why? Because when Chronon last
sampled this thread, `bar()` was the top frame - it was the function
actively executing. Its line number was captured at that moment. But
since then, `bar()` has called `new1()`, which means it has advanced
past the line Chronon recorded - it's now sitting at the line
containing the call to `new1()`. Its cached line number is stale. By
contrast, `foo()` and `main()` were already paused at their respective
call instructions (the call to `bar()` and the call to `foo()`) and
haven't moved. Callers are frozen at their call sites and are always
safe to reuse. Chronon revalidates the bookmark pair before accepting the
cached tail.

The public counters use a slightly different distinction. `hits` means no real
frame preceded the bookmark in the old cached slot; new live calls may still
sit above that bookmark. `partial_hits` means one or more real cached frames
popped before the bookmark match. These accounting names do not determine
whether the unchanged-top I/O fast path was available.

### Cache miss

The local lookup cannot propose a caller tail. This includes a null bookmark,
no slot for the thread state, no matching bookmark in the old slot, or an
inconsistent sequence. Chronon bookmarks the current top when necessary, walks
the full stack, validates it, and stores it when capacity permits.

Each cache slot stores the list of frame addresses (for lookup), their raw
caller links and walked depths (for validation and limits), and the parsed
frame data (shared via reference counting on stable hits). The default holds
32 thread-state slots and up to 2048 emitted frames per slot. Slots are
evicted only under pressure, and slots used in the current or immediately
previous sampling sweep are protected from eviction to avoid thrashing.
Fresh CPython thread states start with a null bookmark, so a recycled thread-
state address cannot validate an old slot before Chronon replaces it.

---

## The code object cache

Every frame points to a code object - the compiled representation
of a function, containing its name, source file, and line number table.
Code objects are **immutable**: once created, their contents never
change. This makes them ideal for caching. But there is a catch: code
objects can be **destroyed**, and their addresses can be **reused**.

Consider this Python code:

```python
handlers = []
for name in ["alice", "bob", "charlie"]:
    handlers.append(lambda x, n=name: f"hello {n}: {x}")
```

Each iteration of the loop creates a **new** lambda code object. When
the loop moves to the next iteration, the previous lambda's code object
may be garbage-collected and its memory freed. The allocator is then
free to place a completely different code object at the same address.

If Chronon cached code object metadata by address alone, a stale cache
entry at address `0x1234` (the old lambda for `"alice"`) could be
returned for a new, unrelated code object that the allocator happened
to place at the same address. The profiler would report the wrong
function name and wrong line numbers.

On Python 3.14+ and Chronon's patched 3.12 runtime, CPython exposes a
code-object **generation counter** that changes when code objects are
destroyed. Chronon reads this generation on each sample. When it changes,
the entire code object cache is cleared - simple and correct. In practice,
generation changes are rare during steady-state profiling. Most code loading
happens at startup. Dynamic `import` or `exec()` during profiling may trigger
a flush as old code is collected, but the cache quickly repopulates with the
hot code objects on subsequent samples.

Parsing a code object requires multiple remote reads: the struct itself
(~200 bytes), the qualified name string, the filename string, and the
linetable (which can be several KB). On cache hit, all of this is
skipped. The cache operates at two levels: first, it maps a code
object's address to its function name, filename, first line number,
and linetable; second, it maps (code object, bytecode offset) pairs to
resolved source locations (line, column), avoiding re-parsing the
compressed linetable for the same bytecode position twice.

---

## Free-threaded Python

Python 3.13 introduces **free-threaded** builds (`--disable-gil`) where
the Global Interpreter Lock is removed, allowing true parallel execution
of Python bytecode across threads. This fundamentally changes how Chronon
must read bytecode and resolve line numbers.

In traditional CPython, the GIL ensures only one thread executes Python
bytecode at a time. CPython's bytecode contains **inline caches** - mutable slots embedded directly in the bytecode array that store
specialization data (type information, call targets, etc.) for the
adaptive interpreter. Under the GIL, only one thread mutates these
caches at a time, so there are no data races.

Without the GIL, multiple threads can execute the same function's
bytecode simultaneously. If they shared a single bytecode array,
concurrent cache mutations would cause data races. In Python 3.14t+,
CPython solves this with **Thread-Local Bytecode Caches** (TLBC): each
thread gets its own copy of the bytecode, including its own inline
caches.

Each code object has a `co_tlbc` field - an array indexed by thread
index. Each slot points to that thread's private bytecode copy:

```mermaid
graph LR
    CO["PyCodeObject\n.co_tlbc"] --> T0["[0] → 0xAAAA"]
    CO --> T1["[1] → 0xBBBB"]
    CO --> T2["[2] → 0xCCCC"]
    CO --> T3["[3] → NULL"]
```

Each thread's bytecode copy has its own inline caches with potentially
different specialization states - thread 0 might specialize a
`LOAD_ATTR` to `LOAD_ATTR_SLOT` while thread 1 specializes the same
instruction to `LOAD_ATTR_INSTANCE_VALUE`, depending on the types each
thread encounters.

This matters for profiling because line number resolution depends on
the bytecode. To figure out what line of source code a frame is
executing, Chronon needs the bytecode offset - the distance between
the current instruction pointer and the start of the bytecode array.
In a GIL build there's one bytecode array per code object and the
offset calculation is straightforward. In a free-threaded build, each
thread has its own bytecode copy at a different address, so Chronon
must first figure out *which* copy this thread is using before it can
compute the offset.

The full resolution path for a single frame looks like this:

1. Read the thread's TLBC index from its thread state.
2. Read the code object's `co_tlbc` array.
3. Index into the array to find that thread's bytecode address.
4. Compute the bytecode offset: `instruction_pointer - bytecode_address`.
5. Resolve the offset to a line number via the linetable.

Without caching, steps 2-3 add **two extra remote reads** per frame on
top of the normal code object reads. For a 50-frame stack, that's 100
additional syscalls - doubling the cost of line number resolution.

The insight that makes caching possible is that `co_tlbc` arrays
are **immutable once populated** for a given thread index. When thread 0
first executes a function, CPython allocates a bytecode copy and stores
its address in `co_tlbc[0]`. That slot never changes for the lifetime
of thread 0. So once Chronon reads a `co_tlbc` array, it can cache the
entire mapping and reuse it on every subsequent sample - turning those
two remote reads per frame into a local hash table lookup.

The cache maps each code object's address to its full TLBC array
(thread index → bytecode pointer). On a cache hit, Chronon skips the
remote reads entirely: it looks up the code object, indexes into the
cached array with the thread's TLBC index, and gets the bytecode
address immediately.

The complication is that thread indices can be **reused**. When thread 5
exits, CPython may assign index 5 to a newly created thread. The new
thread gets its own bytecode copies at completely different addresses,
but the cached TLBC array still holds the old thread 5's pointers.
Using those stale pointers would compute the wrong bytecode offset and
report the wrong line numbers - a correctness bug, not just a
performance issue.

!!! danger "Stale TLBC entries"
    If thread 5 exits and a new thread reuses index 5, the cached entry
    at `co_tlbc[5]` still points to the old thread's bytecode copy. Using
    it would compute the bytecode offset against the **wrong base address**,
    producing incorrect line numbers.

CPython tracks a **TLBC generation counter** that increments whenever
threads are created or destroyed. Chronon reads this counter on every
sample and uses it for two levels of invalidation:

- **Wholesale invalidation**: when the generation counter changes since
  the last sample, the entire TLBC cache is cleared. This is the big
  hammer - simple and correct. It catches all possible staleness in one
  shot.

- **Per-entry staleness check**: each cached entry records the
  generation it was created in. On every lookup, Chronon compares the
  entry's generation against the current one. If they don't match, the
  entry is removed immediately and treated as a miss. This catches
  entries that survived a generation change (e.g., if the cache wasn't
  fully cleared due to a race) and provides defense in depth.

In practice, TLBC generation changes are infrequent during steady-state
profiling - threads are typically created at startup and live for the
duration of the program. The cache stays warm for long stretches,
eliminating those two extra reads per frame for the entire session.

Python 3.13t is free-threaded but does not expose the TLBC offset fields
Chronon needs. In that case, Chronon falls back to shared-bytecode
offset computation and does not enable TLBC caching.

---

## Zero-copy frames

Without careful design, cache hits still require copying frame data.
A 50-frame stack with a cached tail of 45 frames would mean duplicating
45 frame structs just to return them to the collector.

Chronon avoids this by reference-counting cached frame data. On a stable
**unchanged-top hit**, the fresh active frame is combined with a shared caller
chain. The first stable hit may clone the slot once to create that shared
snapshot; later hits only increment its reference count. When the updated chain
fits, a partial hit splices the fresh prefix into the slot for future samples.
The current result copies the retained `FrameInfo`s because creating a shared
snapshot that the next splice would invalidate is more expensive. String fields
inside those frames remain reference-counted.

---

## Putting it all together

Cached callers bypass the code-object and location caches because they are
already parsed. Fresh frames still use both caches.

Chronon tracks hit rates for all caches and reports them at the end of
profiling. The frame cache reports hits, partial hits, miss causes, frames
served from cache, evictions, refused stores, and overflows. The code object
cache reports hits, misses, and generation invalidations. The TLBC cache
reports hits, misses, invalidations, and stale removals.

High frame cache hit rates (> 90%) are typical for production workloads
where threads spend most of their time in stable call stacks. Low hit
rates suggest highly dynamic call patterns or very fast function
turnover.

## See also

- [Sampling Python](sampling-python.md)
- [Process Lifecycle](process-lifecycle.md)
- [Binary Profile Format](binary-format.md)
- [Guide: Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)
- [Guide: CLI Reference](../guide/cli-reference.md)

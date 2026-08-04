# Why Chronon

Python has good profiling tools, but no single one covers every production need.
In-process profilers like cProfile require code changes or relaunching the target.
External profilers like py-spy, Austin, and Tachyon can attach to running processes, but each leaves gaps:
native frame visibility is limited or expensive, sample fidelity degrades at high rates, and none of them can help you debug a process after it has already crashed.

Chronon is built to close those gaps: external attach, high-fidelity hybrid stacks, and post-mortem core dump analysis in a single tool.

## Profiler comparison

Python has many profilers, each with trade-offs. Here is how Chronon fits in:

**In-process tracing profilers** like **cProfile** and **yappi** hook into CPython's `PyEval_SetProfile` callback.
They require code changes or a wrapper to start, cannot attach to running processes, and add overhead proportional to the number of function calls (2 to 10x slowdown).
None of them see native frames or support core dumps.

**py-spy** and **Austin** are external, out-of-process profilers, closer in spirit to Chronon.
Both read process memory via `process_vm_readv`, can attach by PID without restarts, and can follow subprocesses.
Both support native frames, but at a cost: py-spy's `--native` mode requires pausing the target and issues multiple syscalls per frame to unwind native stacks, causing it to fall behind the target frequency at high sample rates.
In non-blocking Python-only mode, reading frames while the target runs can produce torn stacks.
Austin's `austinp` variant uses `ptrace` + `libunwind` to capture native stacks, which pauses the target on every sample and adds significant overhead.
In practice, neither can sustain high sample rates with native unwinding enabled.
Neither can analyze core dumps.

**Tachyon** is the new stdlib sampling profiler shipping with CPython 3.15 (`profiling.sampling`).
It is also external and out-of-process, reads memory via `process_vm_readv` using `_Py_DebugOffsets`, and can attach by PID. Zero install required on any Python 3.15 system.
Tachyon supports multiple profiling modes (wall, CPU, GIL, exception) and validates stacks through the entry frame for reliability.
Tachyon is fast, nearly as fast as Chronon for Python-only sampling.
However, it has no native C/Rust frame unwinding and does not support core dump analysis.

**Chronon** builds on the same external-attach approach but pushes further on speed, native visibility, and post-mortem analysis:

<div class="profiler-comparison" markdown>

| | Chronon | Tachyon | py-spy | Austin |
|---|---|---|---|---|
| **Basics** | | | | |
| Attach without restart | :material-check: | :material-check: | :material-check: | :material-check: |
| Subprocess tracking | :material-check: | :material-check: | :material-check: | :material-check: |
| Blocking mode | :material-check: | :material-check: | :material-check: | |
| Multiple profiling modes | :material-check: | :material-check: | :material-check: | :material-check: |
| Multiple output formats | :material-check: | | :material-check: | :material-check: |
| **Speed & efficiency** | | | | |
| 100+ kHz sampling (Python) | :material-check: | :material-check: | | |
| 10+ kHz sampling (native) | :material-check: | | | |
| Low overhead[^1] | :material-check: | :material-check: | | |
| Multi-level frame caching | :material-check: | | | |
| Reliable stacks (entry frame validation) | :material-check: | :material-check: | | |
| Streaming output[^2] | :material-check: | | | |
| **Native code visibility** | | | | |
| Native frames | :material-check: | | :material-check: | :material-check: |
| Offline native unwinding[^3] | :material-check: | | | |
| Inline symbols + debuginfod | :material-check: | | | |
| AArch64 native profiling | :material-check: | | | |
| **Diagnostics** | | | | |
| Rich thread state[^4] | :material-check: | | | |
| Local variable inspection | :material-check: | | :material-check:[^5] | |
| Core dump analysis | :material-check: | | | |
| **Compatibility** | | | | |
| Free-threaded Python (no-GIL) | :material-check: | | | |
| Auto-support future CPython[^6] | :material-check: | | | |
| Compact binary output[^7] | :material-check: | | | |

</div>

[^1]: "Low overhead" here means at sustained high sample rates (10+ kHz). At moderate rates (~100 Hz), all external profilers in the table have low overhead in their non-blocking modes.
[^2]: Samples are streamed to disk incrementally during profiling. py-spy buffers all samples in memory until the session ends, so profiler RAM usage grows linearly with session length.
[^3]: Linux captures registers and stack memory, resumes the target immediately, then unwinds in the profiler process. macOS performs the raw frame walk while stopped because it may need additional task-memory reads, then resumes before symbolization. py-spy and Austin hold the target paused during their entire unwind.
[^4]: Chronon tracks 5 per-sample flags (GIL held, on-CPU, in GC, has exception, GIL requested). py-spy exposes 2 (GIL holder, idle/active).
[^5]: py-spy's `dump --locals` shows local variable names and basic `repr()` values for a limited set of types. It requires a live process (no core dump support) and pauses the target to call into the interpreter. Chronon reads raw `PyObject` memory without executing any code, handles more types (dicts with combined/split storage, sets, frozensets, bytes, nested containers with bounded traversal and cycle detection), and works on both live processes and core dumps.
[^6]: Via CPython's `_Py_DebugOffsets` metadata (3.12+). py-spy requires per-version `bindgen` struct definitions for each CPython release.
[^7]: Deduplication, LEB128 varint encoding, delta-compressed timestamps, RLE for repeated stacks, optional zstd. Typical output is 200–400x smaller than equivalent JSON.

For implementation details, see [How Chronon Works](internals/index.md).

## Sample rate scaling

The charts below compare Chronon and py-spy on **achieved vs target sample rate**, showing how well each profiler keeps up with the requested sampling frequency.
A line closer to the diagonal means the profiler delivers the rate you asked for.

### Normal mode

This is the default profiling mode and the most relevant for day-to-day use.
Both profilers read process memory without pausing the target, so samples are collected while the application runs at full speed.
The question is whether the profiler can actually sustain the requested sample rate as you push it higher.

<div class="comparison-shell comparison-shell--guide" data-comparison-shell data-mode="normal" data-plot-type="achieved" markdown>

<div class="comparison-plot" data-compare-plot markdown>
  <div class="hero-loading">Loading scaling chart...</div>
</div>

</div>

### Blocking mode

In blocking mode, the profiler pauses target threads briefly during each sample to get a consistent snapshot of the call stack.
This eliminates torn stacks (partially-read frames caused by the target mutating memory mid-read) at the cost of higher intervention.
The trade-off is worth it when you need deterministic stack capture, for example when diagnosing rare race conditions.

<div class="comparison-shell comparison-shell--guide" data-comparison-shell data-mode="blocking" data-plot-type="achieved" markdown>

<div class="comparison-plot" data-compare-plot markdown>
  <div class="hero-loading">Loading scaling chart...</div>
</div>

</div>

### Native mode

Native mode captures both Python and C/C++/Rust frames in a single trace.
The profiler reads hardware registers and unwinds native stacks via DWARF tables, then merges them with the Python frame chain.
This is more expensive per sample than Python-only modes because the target must be briefly paused to read CPU registers, and the unwinder must walk the full native call stack.

<div class="comparison-shell comparison-shell--guide" data-comparison-shell data-mode="native" data-plot-type="achieved" markdown>

<div class="comparison-plot" data-compare-plot markdown>
  <div class="hero-loading">Loading scaling chart...</div>
</div>

</div>

## Profiling overhead

A profiler that delivers high sample rates is only useful if it does not slow the target down.
The chart below shows **profiling overhead vs target sample rate**. Less overhead is better.
Use the mode buttons to compare overhead across profiling configurations.

<div class="comparison-shell comparison-shell--guide" data-comparison-shell data-plot-type="overhead" markdown>

<div class="comparison-controls" markdown>
  <button class="comparison-btn is-active" data-mode="normal">Normal</button>
  <button class="comparison-btn" data-mode="blocking">Blocking</button>
  <button class="comparison-btn" data-mode="native">Native</button>
</div>

<div class="comparison-plot" data-compare-plot markdown>
  <div class="hero-loading">Loading scaling chart...</div>
</div>

</div>

<div class="benchmark-notes" markdown>

In **normal mode**, Chronon maintains near-zero overhead across the full frequency range.
**Blocking mode** adds intervention cost from pausing threads, but Chronon's bulk-copy approach keeps it well below py-spy.
**Native mode** is the most expensive due to register reads and DWARF unwinding, yet overhead remains manageable even at high rates.

</div>

## Chronon vs py-spy: how Chronon is faster

py-spy is a well-known external sampling profiler for Python, written in Rust.
Chronon shares the same core idea — out-of-process, memory reading, zero instrumentation — but the implementation diverges in ways that matter at scale.
The table above shows *what* Chronon can do; this section explains *why* it is faster.

### Bulk chunk reads vs per-frame syscalls

py-spy issues **one `process_vm_readv` call per frame** in the Python stack.
A typical 50-frame stack means 50+ syscalls per sample, each costing ~1 μs.
As the requested rate climbs past ~200 Hz, py-spy begins reporting "late samples" — the profiler cannot keep up.

Chronon exploits the fact that CPython allocates `_PyInterpreterFrame` objects in contiguous chunks.
It copies an entire chunk in a **single syscall**, reducing per-sample syscalls by roughly 5x.
Combined with multi-level caching, this lets Chronon sustain **100+ kHz** in Python-only mode.

### Capture-and-release native unwinding

py-spy's `--native` mode holds the target **paused for the entire unwind**: reading registers, walking DWARF tables frame by frame via `libunwind`, and resolving symbols — all while the application is stopped.

Chronon uses a **capture-and-release** strategy:

1. **Stop** the thread and bulk-copy CPU registers plus 128 KiB of raw stack memory.
2. **Resume** the thread immediately.
3. **Unwind offline** on the profiler's own copy using a three-tier strategy: DWARF `.eh_frame` tables first, compact unwind info on macOS, and frame-pointer walking as a fallback.

The target is paused for microseconds, not milliseconds.
This is why Chronon sustains **10+ kHz native sampling** — a rate no other Python profiler achieves.

### Multi-level caching

py-spy keeps a single 65k-entry LRU for resolved native symbols.
Python frame data is re-read from target memory on every sample with no caching layer.

Each frame in a Chronon sample references the frame struct itself, the code object it points to, the line-number mapping for the current bytecode offset, and (on free-threaded builds) the thread-local bytecode pointer.
To avoid redundant memory reads, Chronon caches all of these at multiple levels:

| Cache | What it avoids per sample | When it's refreshed |
|---|---|---|
| Frame chunk | One `process_vm_readv` per Python frame | Hits are validated against CPython's per-thread `last_profiled_frame` pointer and pop sequence |
| Code object | Re-reading `PyCodeObject` plus its filename, qualname, and line table; re-parsing the line table to map a bytecode offset to a source line | When CPython's code-object generation counter ticks (module imports, `exec`) |
| Thread-Local Bytecode | Re-reading the per-thread bytecode pointer array off each code object (free-threaded 3.14+) | When the interpreter's TLBC generation counter ticks (thread create/destroy) |
| Native symbol | DWARF lookups and debuginfod fetches (occasionally over HTTP) for an instruction address | Only when the loaded module list changes |

Repeated stack samples — the common case in any real workload — hit these caches instead of issuing syscalls.

### Stack validation

In nonblocking mode, py-spy reads the frame list while the target is mutating it.
This produces **torn stacks** — partially-read frames that mix old and new state.
py-spy has no mechanism to detect these; corrupted samples are silently included in the output.

Chronon validates every sample against CPython's **entry-frame chain**, a secondary pointer structure that is updated atomically.
If a sample fails validation it is discarded rather than polluting the profile.
This is the same technique used by Tachyon in the CPython standard library.

### Streaming output for long sessions

py-spy buffers **every sample in memory** for the entire session.
Nothing is written to disk until the session ends.
At 1 kHz with 4 threads, a one-hour session accumulates roughly 1.8–3.6 GB of RAM — and a ten-hour session can exhaust available memory entirely.

Chronon writes samples to disk **continuously** during the session, rather than holding them in memory until the end.
The binary format is also aggressive about exploiting repetition: when the current stack matches the previous sample exactly, only a counter is incremented; when only the topmost frames differ, only those new frames are recorded; otherwise the full stack is written.
In practice, a single hot-loop sample compresses to a small number of bytes.

The only in-memory structures that grow are the string and frame deduplication tables, which scale with the number of **unique** code paths, not with session duration.
A typical program has a few thousand unique frames — so a 10-hour session uses roughly the same profiler memory as a 10-second session.

## Next steps

- **[Tutorial](guide/tutorial.md)**: Install Chronon and run your first profile in under a minute.
- **[How Chronon Works](internals/index.md)**: Architecture walkthrough covering attach, sample, and finalize.

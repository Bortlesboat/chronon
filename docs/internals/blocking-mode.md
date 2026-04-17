# Blocking vs Non-blocking Sampling

When Chronon samples a Python process, it needs to read a chain of
pointers out of the target's memory: start at `ThreadState.current_frame`,
follow `frame.previous` to the next frame, follow that frame's
`frame.previous`, and so on until the chain ends. This walk takes multiple
reads, and the target process is still running while those reads happen.
If the target pushes or pops a frame between any two reads, Chronon sees
an inconsistent chain -- a **torn stack**. The frame it just read might
point to a frame that no longer exists, or the frame it's about to read
might have been replaced by a completely different function.

Chronon never produces corrupted output from a torn stack. When it detects
one (by validating pointers and code-object metadata at every step), it
discards the sample and increments an internal error counter. The sample
is simply lost. For statistical profiling this is fine: losing a handful
of samples out of thousands doesn't change the profile in any meaningful
way. But in some workloads -- programs that create and destroy frames
very rapidly, deep recursion with frequent returns, or when you need every
single sample to count -- the discard rate can become noticeable.

The `--blocking` flag exists to address this. It tells Chronon to
**suspend sampled threads** before reading their stacks, eliminating torn
stacks entirely at the cost of briefly pausing the target.

---

## Non-blocking mode (the default)

By default, Chronon reads process memory while the target keeps running.
It calls `process_vm_readv` on Linux or `mach_vm_read_overwrite` on macOS
to copy frame data out of the target's address space, and the target
never knows it's being observed. There is no signal delivery, no ptrace
attachment, no thread suspension. The profiler is just another process
reading memory.

The overhead on the target is effectively zero -- it doesn't slow down
at all, and the profiler does a handful of small memory reads per sample.
The cost is that some fraction of samples will be torn. In practice, the
torn-stack rate is low: Python frames are relatively long-lived (compared
to the microseconds it takes to walk a chain), so the window for
inconsistency is small. The `--show-stats` flag reports the discard rate
at the end of a session.

---

## Blocking mode (`--blocking`)

When `--blocking` is passed, Chronon suspends the sampled thread before
reading its stack. The sequence for each sample is:

1. Suspend the thread.
2. Read the Python frame chain from frozen memory.
3. Resume the thread.

Because the thread is stopped during the read, the frame chain cannot
change, and torn stacks become impossible. Every sample produces a valid,
complete stack trace.

The cost is that the target thread is paused for the duration of the read.
A single Python frame-chain walk typically takes on the order of tens of
microseconds -- fast, but not zero. At high sample rates, or when many
threads are being sampled, the cumulative pause time becomes a measurable
fraction of wall-clock time. The overhead scales linearly with sample
rate and thread count.

### How suspension works

The mechanism for suspending threads is platform-specific.

**On Linux**, Chronon uses **ptrace**. At the start of profiling, it
calls `ptrace(PTRACE_SEIZE)` on each thread in the target process. This
establishes a tracing relationship without stopping the thread -- the
target keeps running normally. When a sample is needed, Chronon calls
`ptrace(PTRACE_INTERRUPT)` to halt the thread, reads its stack, then
calls `ptrace(PTRACE_CONT)` to let it resume. This is the same
seize-once pattern described in
[Controlling the target process](native-unwinding.md#controlling-the-target-process),
and it is designed to be lightweight: no signals are delivered, and the
thread doesn't observe the stop.

**On macOS**, Chronon uses **Mach thread suspension**. It obtains a task
port via `task_for_pid`, enumerates threads with `task_threads`, and
suspends individual threads with `thread_suspend`. After reading the
stack, it calls `thread_resume`. Each thread maintains a suspend count,
and the thread only runs when the count reaches zero.

!!! info "Ptrace is shared state"
    On Linux, only one process can ptrace a thread at a time. When Chronon
    is using `--blocking`, no other debugger or profiler can attach to the
    same threads. This is a kernel limitation, not a Chronon design
    choice. Non-blocking mode does not use ptrace and has no such
    constraint.

---

## Interaction with `--native`

The `--blocking` and `--native` flags control different things, but they
overlap in an important way.

`--native` enables native stack unwinding: capturing the hardware call
stack (C/C++/Rust frames) alongside the Python frame chain. Native
unwinding **always requires thread suspension**, because the profiler
must read CPU registers (RIP, RSP, RBP on x86-64; PC, SP, FP, LR on
AArch64), and registers can only be read from a stopped thread. This
suspension happens automatically whenever `--native` is active,
regardless of whether `--blocking` is set. See
[Why we must stop the target](native-unwinding.md#why-we-must-stop-the-target)
for the full explanation.

`--blocking` controls whether the **Python frame-chain read** also
happens under suspension. Without `--blocking`, the Python frames are
read from live memory (non-blocking), and only the native capture uses
suspension. With `--blocking`, both reads happen while the thread is
frozen.

In practice, when `--native` is active, the thread is already stopped
for register and stack capture, and the Python frame read happens in
the same window. Adding `--blocking` on top of `--native` is therefore
redundant in most cases -- the thread is already suspended. The flag
exists independently because it is useful for **Python-only** profiling,
where there is no native capture and no automatic suspension.

| Flags | Python frame read | Native capture | Thread suspended? |
|-------|-------------------|----------------|-------------------|
| *(default)* | Non-blocking | N/A | No |
| `--blocking` | Blocking | N/A | Yes, for each sample |
| `--native` | Non-blocking | Blocking | Yes, for native capture |
| `--native --blocking` | Blocking | Blocking | Yes (same as `--native` alone in practice) |

---

## Trade-offs

Non-blocking mode has effectively zero overhead on the target -- the
profiler reads memory without any coordination, and the target never
changes behavior. The cost is torn stacks: some fraction of samples will
be discarded because the frame chain was mutated during the read.
For most workloads the rate is well under 1%, because Python frames are
long-lived relative to the microseconds a chain walk takes.

Blocking mode eliminates torn stacks entirely, but introduces a
suspend/resume cycle per sample. Each cycle pauses the sampled thread
for the duration of the frame-chain read (typically tens of
microseconds). At moderate sample rates this is negligible. At high
rates, or when sampling many threads, the cumulative pause time becomes
a measurable fraction of wall-clock time. The overhead scales linearly
with sample rate.

When `--native` is active, threads are already suspended for register
and stack capture, so `--blocking` adds no additional suspension cost.
The flag is primarily relevant for Python-only profiling, where there
is no native capture and therefore no automatic suspension.

---

## See also

- [Sampling Python](sampling-python.md)
- [Native Stack Unwinding](native-unwinding.md)
- [Process Lifecycle](process-lifecycle.md#ptrace-across-the-lifecycle) -- Ptrace during spawn startup (TRACEME/TRACEEXEC), distinct from the SEIZE-based suspension described here
- [Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)

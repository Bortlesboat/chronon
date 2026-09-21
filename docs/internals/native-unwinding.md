# Native Stack Unwinding

When you profile a Python program with Chronon's default mode, you see
Python function names: `my_module.process_data`, `json.loads`,
`socket.recv`. This is exactly what you want most of the time. But
sometimes you hit a wall: a function is slow and you can't tell why. Maybe
`numpy.dot` shows up in your profile taking 40% of the time, but *which
part* of NumPy's C implementation is responsible? Maybe your program is
spending time in the garbage collector, but you want to know which GC
phase. Maybe you're calling a C extension and you want to see the full
chain of C function calls between your Python code and the kernel.

This is what native profiling solves. With `--native`, Chronon captures
the **full machine-level call stack** of each thread: every C, C++, and
Rust function call, alongside the Python frames. The result is a
**hybrid profile** that shows Python frames interleaved with native
frames in their true execution order.

This page explains how Chronon stops the target, reads its CPU registers
and stack memory, and unwinds the hardware call chain. The two companion
pages cover the next stages of the pipeline:
[Modules and Symbols](modules-and-symbols.md) (mapping addresses to
binaries and function names) and [Hybrid Merging](hybrid-merging.md)
(stitching the native and Python stacks together).

!!! note "Scope"
    This page covers the `--native` and `--native-only` modes on Linux and
    macOS. The default Python-only mode is documented in
    [Process Lifecycle](process-lifecycle.md#finding-pyruntime).

---

## Two kinds of call stacks

To understand native profiling, you first need to understand that a running
Python program has **two call stacks** at all times, and they are completely
different things.

### The Python call stack

When Python executes your code, it maintains its own internal bookkeeping
of function calls. Each active function call is represented by a
`_PyInterpreterFrame` struct in CPython's memory, and these frames form a
linked list: each frame points to the one that called it. This is the stack
you see in a Python traceback:

```
File "app.py", line 42, in process_data
File "app.py", line 18, in main
File "app.py", line 5, in <module>
```

Chronon's default mode reads this linked list directly from the target's
memory (see [Process Lifecycle](process-lifecycle.md#finding-pyruntime)). It doesn't need to
stop the process or interact with it in any special way; it just reads
memory.

### The hardware call stack

Underneath Python's bookkeeping, the CPU is executing **machine code**. The
CPU has its own mechanism for tracking function calls that has nothing to do
with Python's linked list. When a C function calls another C function, the
CPU records where to return to by pushing an address onto a region of memory
called **the stack**. This happens at the hardware level, governed by the
CPU's instruction set, not by Python.

When CPython runs your Python code, the CPU is really executing C functions
inside the interpreter --`_PyEval_EvalFrameDefault` (the bytecode evaluation
loop), `PyObject_Call`, `cfunction_call`, and so on. When you call a C
extension like NumPy, control passes from the interpreter's C code to
NumPy's C code. When the OS needs to do something (allocate memory, read
from a socket), control passes into kernel code. All of these transitions
are recorded on the hardware stack.

The hardware stack is where the real execution time is spent. The Python
call stack is an abstraction *on top of it*. Native profiling looks at both.

### Why you need both

You might wonder: if the hardware stack records everything, why bother with
the Python stack at all? The answer is that the hardware stack doesn't know
about Python. When CPython is executing your Python function `process_data`,
the hardware stack just shows `_PyEval_EvalFrameDefault`, the same
function that evaluates *every* Python function. If you have ten Python
frames, the hardware stack shows `_PyEval_EvalFrameDefault` ten times
(or, in recent CPython versions, a tangle of tail-call stubs). There is no
way to recover the Python function names, source files, or line numbers
from the hardware stack alone.

Conversely, the Python stack doesn't know about native code. If your Python
code calls a C extension, all the Python stack shows is the Python function
that made the call. Everything that happens inside the C extension (memory
allocation, system calls, other C function calls) is invisible.

Hybrid profiling reads *both* stacks and stitches them together. The result
shows Python function names where they belong and native function names
everywhere else, giving you complete visibility into what the program is
actually doing.

---

## How the CPU tracks function calls

Before we can explain how Chronon reads the hardware call stack, we need to
understand what the CPU actually does when one function calls another. The
details differ between x86-64 and AArch64, but the core idea is the same:
the CPU needs to remember where to go back to.

### On x86-64

When a function calls another function, the CPU executes a `CALL`
instruction. This does two things:

1. **Pushes the return address onto the stack.** The return address is the
   address of the instruction *after* the `CALL`, the place execution
   should resume when the called function finishes.
2. **Jumps to the target function.**

When the called function finishes, it executes a `RET` instruction, which
pops the return address off the stack and jumps back to it.

This means the stack is a record of the call chain. If `main` calls
`process`, which calls `compute`, the stack looks like this:

```
         ┌─────────────────────────────┐
   RSP → │ local variables of compute  │  ← top of stack (low address)
         ├─────────────────────────────┤
         │ return address → process    │
         ├─────────────────────────────┤
         │ local variables of process  │
         ├─────────────────────────────┤
         │ return address → main       │
         ├─────────────────────────────┤
         │ local variables of main     │
         └─────────────────────────────┘     (high address)
```

Each return address tells you who the caller was. If you could read this
stack and extract all the return addresses, you'd reconstruct the complete
call chain. That is exactly what stack unwinding does.

### On AArch64 (ARM64)

AArch64 works differently. Instead of pushing the return address onto the
stack, the `BL` (Branch with Link) instruction stores the return address
in a dedicated CPU register called the **Link Register** (LR, also known
as x30). The called function returns with `RET`, which jumps to the address
in LR.

This means leaf functions (functions that don't call anything else) never
touch the stack at all. They can execute and return without performing a
single memory write, which is one of the reasons AArch64 can be more
efficient for small functions. But functions that *do* call other functions
have a problem: the next `BL` will overwrite LR with a new return address,
destroying the old one. So they save LR to the stack in their **prologue**
(the first few instructions of the function) and restore it in their
**epilogue** (the last few instructions, just before returning).

The end result is similar to x86-64: the stack contains a chain of saved
return addresses that the unwinder can follow. But there is one important
difference for the unwinder: the return address for the *current* function
might still be in the LR register rather than on the stack, depending on
whether the function has executed its prologue yet. This means the unwinder
needs to read LR as part of the initial register capture, and use it for
the first frame before switching to the stack-based chain for subsequent
frames.

### The frame pointer chain

Many compilers also maintain a **frame pointer**, a register that points
to a fixed position in the current stack frame. On x86-64 this is **RBP**;
on AArch64 it's **FP** (x29). When a function sets up its stack frame, it
saves the *caller's* frame pointer and sets the frame pointer to the current
position. This creates a linked list through the stack:

```
         ┌──────────────────────────────┐
   RSP → │ ...                          │
         ├──────────────────────────────┤
   RBP → │ saved RBP (→ process frame) ─┤──┐
         │ return address → process     │  │
         ├──────────────────────────────┤  │
         │ ...                          │  │
         ├──────────────────────────────┤  │
         │ saved RBP (→ main frame)    ─┤←─┘──┐
         │ return address → main        │     │
         ├──────────────────────────────┤     │
         │ ...                          │     │
         └──────────────────────────────┘     │
                                              └→ ...
```

Following this chain is the simplest way to unwind a stack: read the frame
pointer, follow it to the saved frame pointer, read the return address next
to it, repeat. Each step costs exactly two memory reads, which makes it
very fast.

However, most release builds on x86-64 **omit frame pointers**
(`-fomit-frame-pointer`, which is the compiler default). The reason is
practical: x86-64 only has 16 general-purpose registers, and dedicating
one of them to the frame pointer means the compiler has one fewer register
to work with. This forces more variables to be "spilled" to memory, which
is slower. For code with heavy register pressure: tight inner loops,
math-heavy functions. The difference is measurable. So the compiler omits
the frame pointer by default, using RBP as a general-purpose register
instead, and relies on DWARF unwind information for debuggers and profilers
that need to walk the stack. Without frame pointers, the linked list simply
isn't there, and the unwinder needs another strategy. That strategy is
DWARF, which we'll cover shortly.

!!! info "Frame pointers are making a comeback"
    Several major Linux distributions (Fedora, Ubuntu 24.04+) have started
    compiling all system packages with `-fno-omit-frame-pointer`. This
    makes profiling significantly easier and faster. On AArch64, frame
    pointers are enabled by default in the ABI, so they are almost always
    present.

---

## Why we must stop the target

In Python-only mode, Chronon reads memory from the target without stopping
it (see [Reading another process's memory](process-lifecycle.md#reading-another-processs-memory)).
This works because the Python call stack is stored in heap-allocated structs
that the profiler can read with `process_vm_readv` while the target keeps
running.

Native profiling cannot work this way. The information the profiler needs
(the CPU registers and the stack memory) is fundamentally different:

- **CPU registers are per-thread hardware state.** They're not stored in
  regular memory that another process can read. RIP, RSP, RBP. These
  exist only inside the CPU core that is running the thread. There is no
  memory address to point `process_vm_readv` at. You can think of
  registers as tiny scratchpad values that live inside the processor
  itself, separate from RAM. The operating system *can* read them, but
  only by stopping the thread first: the kernel saves the thread's
  register state when it suspends it, and that saved state is what the
  profiler reads. There is no way to peek at a thread's registers while
  it's still running on a core; the values are changing billions of
  times per second.

- **The stack changes constantly.** Every function call pushes data onto
  the stack (return address, saved registers, local variables), and every
  return pops data off. If the profiler tries to read stack memory while
  the thread is running, the data could change between reads, producing
  an inconsistent snapshot. For Python-only profiling this is a minor
  nuisance: a "torn stack" just means some frame pointers are stale, and
  the sample gets discarded. For native unwinding it's catastrophic. The
  DWARF unwinder applies complex rules that depend on the return addresses
  and saved register values being consistent with each other *and* with
  the instruction pointer. If the thread pushes or pops a frame between
  the register read and the stack read, the unwinder will apply the wrong
  rules, follow a garbage pointer, and either crash or produce a
  completely wrong call stack. A single inconsistent byte can derail the
  entire unwind.

So for native profiling, each sample requires briefly **stopping** the
target thread, reading its registers and stack as a single consistent
snapshot, and then letting it continue. This stop-read-resume cycle is the
core of native attaching.

---

## Controlling the target process

The operating system provides debugging interfaces that let one process
stop, inspect, and resume another. These are the same interfaces that
debuggers like GDB and LLDB use. The difference is in how they are used: a
debugger sets breakpoints, single-steps through code, and inspects state
interactively. Chronon does none of that. It stops a thread, reads its
registers and stack as fast as possible, and resumes it, ideally within
microseconds. The goal is to minimize the time the target is paused, since
every microsecond of pause is a microsecond the application isn't doing
useful work.

### On Linux: ptrace

On Linux, process control uses the **ptrace** system call. Chronon uses a
pattern called **seize-once** that is designed for profilers rather than
interactive debuggers:

**1. Seize the threads.**

When native profiling starts, Chronon calls `ptrace(PTRACE_SEIZE)` on each
thread in the target process. This establishes a tracing relationship
without stopping the thread; the target keeps running normally.

!!! info "Why seize instead of attach?"
    The older `PTRACE_ATTACH` sends a `SIGSTOP` to the target, which is
    visible to the process and can interfere with its own signal handling.
    `PTRACE_SEIZE` avoids this: the thread doesn't receive any signal.
    The profiler can interrupt it on demand later, transparently.

**2. Stop a thread when a sample is needed.**

For each sample, Chronon calls `ptrace(PTRACE_INTERRUPT)` on the thread.
This is a lightweight stop: the thread halts without receiving a signal.
The profiler waits (up to 250 ms) for the stop to take effect.

**3. Read the thread's state.**

While the thread is stopped, the profiler reads its registers and stack
memory (described in the next sections).

**4. Resume the thread.**

`ptrace(PTRACE_CONT)` lets the thread run again. If the thread had a
pending signal (e.g. it was stopped by `SIGSTOP` from something else), the
profiler delivers that signal transparently; signals are never swallowed
or lost.

!!! tip "Group stops"
    Threads can be in a special "group-stop" state (e.g. from `SIGSTOP` or
    job control signals like `SIGTSTP`). Resuming these with `PTRACE_CONT`
    would accidentally wake them up. Chronon uses `PTRACE_LISTEN` instead,
    which re-enters the group stop so the thread remains in the state the
    operating system put it in.

**Thread discovery.** Chronon discovers initial threads by listing
`/proc/<pid>/task/`, seizing the leader before enumerating the remaining tasks.
Chronon rescans the same scoped directory at most once every 10 ms during normal
sampling and explicitly seizes new TIDs.
Detach disables discovery before releasing any tracees and leaves it disabled.
Each scan observes the threads present at that instant.

**Thread state tracking.** Each traced thread is in one of these states:

| State | Meaning |
|-------|---------|
| **Running** | Thread is executing normally |
| **Stopped (Interrupted)** | Profiler explicitly stopped the thread via `PTRACE_INTERRUPT` |
| **Stopped (GroupStop)** | Thread is in a group stop (`SIGSTOP`, `SIGTSTP`, etc.) |
| **Stopped (Signal)** | Thread received a signal while being traced |
| **Stopped (Trap)** | Breakpoint or watchpoint (not used by Chronon directly) |

### On macOS: Mach ports

macOS uses a different mechanism based on the Mach microkernel:

**1. Obtain a task port.** `task_for_pid(pid)` returns a Mach port handle
that represents the target process (called a "task" in Mach terminology).
This requires root or an appropriate debugger entitlement (for example,
`com.apple.security.cs.debugger`).

**2. Enumerate threads.** `task_threads(task_port)` returns an array of
Mach thread ports, one per thread in the task. Chronon calls it again on
subsequent samples to discover newly created threads.

**3. Stop and resume.** `thread_suspend(thread_port)` stops a single
thread; `thread_resume(thread_port)` lets it continue. Each thread
maintains a suspend count: suspending increments it, resuming decrements
it, and the thread only runs when the count reaches zero.

**4. Read registers.** `thread_get_state()` fills an architecture-specific
register struct (`x86_thread_state64_t` on Intel Macs or
`arm_thread_state64_t` on Apple Silicon). The "flavor" parameter selects
which register set to read; Chronon uses `x86_THREAD_STATE64` or
`ARM_THREAD_STATE64` respectively.

**5. Read memory.** `mach_vm_read_overwrite()` copies memory from the
target task into the profiler's buffer. This is functionally equivalent to
`process_vm_readv` on Linux, a single call that copies a region of the
target's address space without requiring file I/O.

---

## Reading registers

When a thread is stopped, the profiler reads the CPU register state that
it needs for unwinding. Not all registers matter; only the ones that tell
the unwinder where execution is and how to walk the stack:

### x86-64 registers

| Register | Name | What the unwinder uses it for |
|----------|------|-------------------------------|
| **RIP** | Instruction Pointer | The address of the instruction the thread was executing. This is the "top" of the call stack; it tells us which function the thread is currently in. |
| **RSP** | Stack Pointer | The address of the top of the hardware stack. The unwinder starts reading stack memory from here. |
| **RBP** | Base Pointer | When frame pointers are present, this points to the caller's stack frame, forming a linked list. Even when frame pointers are omitted, DWARF unwind rules sometimes reference RBP. |

On Linux, these are read via `ptrace(PTRACE_GETREGS)`, which fills a
`user_regs_struct` containing all general-purpose registers. On macOS,
`thread_get_state()` with `x86_THREAD_STATE64` returns the equivalent.

### AArch64 registers

| Register | Name | What the unwinder uses it for |
|----------|------|-------------------------------|
| **PC** | Program Counter | Same role as RIP: the current instruction address. |
| **SP** | Stack Pointer | Same role as RSP: the top of the stack. |
| **FP** (x29) | Frame Pointer | Points to the caller's frame. On AArch64, frame pointers are almost always present (they're part of the standard ABI). |
| **LR** (x30) | Link Register | The return address for the *current* function. On x86-64, this would already be on the stack. On AArch64, it may still be in LR if the function hasn't saved it yet. The unwinder needs this register to handle the first frame correctly. |

!!! warning "Pointer Authentication on Apple Silicon"
    On Apple Silicon Macs (AArch64), pointers can contain **Pointer
    Authentication Codes** (PAC) in their upper bits. PAC is a security
    feature: the CPU signs pointers when they are stored and verifies
    them when they are loaded, making it harder for attackers to corrupt
    return addresses or function pointers. But these extra bits mean
    that a raw pointer value read from a register is not a valid memory
    address; the upper bits contain the authentication code, not part
    of the address.

    Chronon strips these PAC bits immediately after reading registers.
    It reads the `machdep.virtual_address_size` sysctl to determine how
    many bits of the pointer are actual address bits (typically 47), then
    masks off the upper bits. Both the PC (instruction pointer) and LR
    (link register) values are stripped, since both can contain PAC
    signatures. SP and FP are not signed on current hardware.

Chronon converts these into an architecture-independent representation so
the rest of the pipeline doesn't need to care about which CPU it's running
on:

```
CapturedRegs::X86_64  { rip, rsp, rbp }
CapturedRegs::Aarch64 { pc, sp, fp, lr }
```

---

## Reading the stack

The registers tell the unwinder *where* the stack is and *where* execution
is. But the actual return addresses (the data the unwinder follows to
reconstruct the call chain) are stored in the stack memory itself, not in
registers. The profiler must read a snapshot of that memory.

Starting from the stack pointer (RSP on x86-64, SP on AArch64), Chronon
reads a block of bytes "upward" (toward higher addresses, since stacks
grow downward). The default size is **128 KiB**, which is enough for most
programs; a typical stack frame is tens to hundreds of bytes, so 128 KiB
covers hundreds of frames of call depth.

### On Linux

The primary mechanism is `process_vm_readv(2)`, the same syscall used for
Python-only profiling. It copies the requested region in a single kernel
call. Even though the thread is already stopped by ptrace, using
`process_vm_readv` is faster than reading via `/proc/<pid>/mem` because
it avoids the procfs memory-access path.
`CHRONON_MEMORY_READER=proc-mem` selects the procfs path for native stack
capture as well as Python and metadata reads.

If the read fails partway through (for example, the stack region spans a
page boundary and the next page is unmapped), Chronon falls back to
**page-by-page reading**. It reads 4 KiB chunks starting from the stack
pointer, stopping at the first unmapped page. This ensures partial stacks
are still captured even when the full 128 KiB isn't readable.

### On macOS

`mach_vm_read_overwrite()` performs the equivalent operation: a single call
copies memory from the target task into the profiler's buffer. If the full
read fails (e.g. because the requested region extends into unmapped
memory), Chronon uses the same page-by-page fallback strategy as on
Linux, reading 4 KiB chunks until the first failure.

!!! tip "Stack size trade-off"
    A larger snapshot captures deeper call stacks but costs more time per
    sample. 128 KiB is enough for nearly all workloads. Extremely deep
    recursion or functions with very large stack-allocated arrays might need
    more, but this is rare in practice.

---

## Unwinding: reconstructing the call chain

At this point the profiler has a frozen snapshot of one thread: its
registers and a chunk of its stack memory. The next step is **unwinding**:
walking through that snapshot to extract the sequence of return addresses,
which tells us the complete chain of function calls.

The basic idea is simple: find the return address for the current frame,
which tells you who the caller was. Then figure out what the registers
looked like *in the caller's frame*, and repeat the process. Each iteration
peels back one layer of the call stack.

The hard part is figuring out where the return address is and how to
restore the caller's registers. There are two main strategies.

### Strategy 1: frame pointer unwinding

If the binary was compiled with frame pointers (`-fno-omit-frame-pointer`),
unwinding is straightforward. The frame pointer register (RBP on x86-64,
FP on AArch64) points to a fixed location in the current stack frame. At
that location, the compiler stores two things: the *caller's* frame
pointer and the return address. So the algorithm is:

1. Read the saved frame pointer and the return address at the location
   pointed to by the current frame pointer.
2. The return address tells you which function the caller was in.
3. The saved frame pointer tells you where to look for the *next* caller.
4. Repeat.

This is fast and simple: each step is just two memory reads. But it only
works when frame pointers are present. On x86-64, most release builds omit
them by default.

### Strategy 2: DWARF unwinding

When frame pointers are absent, the unwinder needs external metadata to
figure out where the return address is for each instruction. This metadata
is called **DWARF unwind information**, and it is stored in a section of
the binary called **`.eh_frame`** (Exception Handling Frame).

!!! info "Why `.eh_frame` exists"
    `.eh_frame` was originally designed for C++ exception handling: when an
    exception is thrown, the runtime needs to unwind the stack to find the
    appropriate `catch` block. But its data is equally useful for profilers
    and debuggers. On Linux, essentially every compiled binary has an
    `.eh_frame` section, even C code that never throws exceptions, because
    the toolchain generates it by default.

!!! info "macOS: Compact Unwind (`__unwind_info`)"
    On macOS, Apple uses a more compact unwind format called
    **`__unwind_info`**, stored in the `__TEXT` segment. This is the
    *primary* unwind format on macOS; most system libraries and
    user-compiled binaries use it instead of (or alongside) `.eh_frame`.
    Compact Unwind encodes common unwind patterns into a single 32-bit
    integer per function, rather than the variable-length bytecode programs
    that DWARF uses. This makes it much faster to look up and decode.

    Chronon (via the framehop crate) tries `__unwind_info` first on macOS.
    If a function's compact encoding is marked as "requires DWARF"
    (indicating a case too complex for the compact format), framehop falls
    through to the `.eh_frame` section as a backup. In practice, the vast
    majority of functions are covered by compact unwind, and `.eh_frame` is
    only needed for special cases like hand-written assembly or very unusual
    prologue sequences.

The `.eh_frame` section contains a table that maps instruction address
ranges to **unwind rules**. The table is organized as a sequence of
**Frame Description Entries** (FDEs), each covering a contiguous range of
instruction addresses. For each range, the rules describe:

- Where the return address is stored: it might be at a specific offset
  from the current stack pointer (e.g. "8 bytes above RSP"), or in a
  register (e.g. LR on AArch64). The answer depends on where in the
  function the thread was interrupted: before the prologue saves the
  return address, the answer is different from after.
- Where the caller's registers were saved: if a function uses RBX, it
  typically saves the old value on the stack in its prologue. The unwind
  rule says where that saved value is, so the unwinder can restore it.
- How to compute the caller's stack pointer; this is called the
  **Canonical Frame Address** (CFA) and is usually defined as "RSP + N"
  for some constant N, or "RBP + 16" when frame pointers are present.

These rules are encoded in a compact bytecode format. The "rules" are
really tiny programs in a stack-based virtual machine: instructions like
"the return address is at CFA - 8" or "RBX was saved at CFA - 16". The
unwinder interprets this bytecode to reconstruct the caller's state.

The unwinding loop works like this:

1. Look up the current instruction pointer (RIP/PC) in the `.eh_frame`
   table to find the FDE that covers this address.
2. Execute the FDE's bytecode rules using the current register values
   and stack memory to compute the CFA, the return address, and any
   saved caller registers.
3. Set the "current" state to the caller's values: the instruction
   pointer becomes the return address, the stack pointer becomes the CFA,
   and saved registers are restored.
4. Repeat until no FDE covers the current instruction pointer (meaning
   we've reached the bottom of the stack, typically `_start` or a
   thread entry point).

The `.eh_frame_hdr` section is a companion to `.eh_frame`. It contains a
sorted index of (instruction address, FDE offset) pairs that allows binary
search. Without it, the unwinder would have to scan the entire `.eh_frame`
section linearly for every frame, parsing each FDE's address range to find
the right one. Since a typical shared library has thousands of FDEs, this
linear scan would be far too slow for a profiler that unwinds hundreds of
stacks per second.

The default native frame limit is 1024 frames per thread. Set
`--native-max-frames` to change it. Native-only capture retains the recovered
frames and adds `<stack truncated>` at the missing caller boundary when the
frame limit or an unwind error stops the walk. Live dumps and binary replay
preserve this marker even when statistics collection is disabled.

With `--show-stats`, the error counters distinguish a frame limit from a stack
read failure. On Linux, a stack copy that is too small can cause the latter;
increase `--native-stack-size` and compare the result. A higher sampling rate
does not increase the memory available to unwind an individual sample.

Linux kernel workers have no user stack and are skipped by native-only
capture. Capture failures from ordinary user threads are counted separately
from failures that occur while unwinding an already captured stack.

Chronon uses the **framehop** crate for DWARF-based unwinding and Compact
Unwind on macOS. The suspension boundary differs by platform:

- Linux copies the required register and stack snapshot, resumes the thread,
  and performs frame walking and symbolization from that local data.
- macOS buffers an initial stack region but can fall back to Mach task-memory
  reads. It therefore completes raw frame walking while the thread is stopped,
  resumes it, and performs symbolization afterward.

Both paths keep symbol loading and resolution outside the suspension window.
Linux also moves the entire frame walk outside that window; macOS retains the
stopped-only raw walk because its fallback reader requires a stable stack.

### Linux JIT code

On 64-bit Linux, the native engine reads the
[GDB JIT interface](https://sourceware.org/gdb/current/onlinedocs/gdb.html/JIT-Interface.html)
for generated names, code ranges and live, relocated `.eh_frame` rules. This supports
`--native`, `--native-only`, `--native-all-threads` and dumps; `--perf` uses
Stackpulse's JIT capture. Both backends demangle names, but neither reads JIT
source locations.

Runtimes must publish GDB registrations. For Numba, enable debug information
before compilation, including when starting a target that Chronon attaches to:

```sh
NUMBA_DEBUGINFO=1 chronon run --native -o profile.svg -- python workload.py
NUMBA_DEBUGINFO=1 chronon run --perf -o profile.svg -- python workload.py
```

Native sampling, dumps and perf recordings share the `stackpulse-jit` registry.
The native module manager supplies Chronon's process-memory reader and installs
accepted symbols and unwind rules. Captured batches retain their symbol identities
when generated code is unregistered or its addresses are reused.

Core-file dumps read the saved registrations once, before unwinding any thread.
Both `dump --core ... --native` and `dump --core ... --native-only` install the
captured JIT symbols and relocated unwind rules. The original executable and
shared-library files must remain available for registry discovery. The registry,
registered ELF images and runtime unwind data must be captured in the core;
reads can span adjacent core segments, but missing process bytes are not replaced
with on-disk library contents. A core remains a snapshot even if the live process
later unregisters or replaces its generated code.

Registrations are polled at most every 100 ms, except after mapping changes.
Polling can miss short registrations and rapid address reuse. Unreadable unwind
data can leave generated names available without a complete stack.

Chronon selects software CPU-clock events for `--perf`. Hardware-cycle events
taken in kernel mode can contain inconsistent saved user registers and stack
data, which produced incorrect callers in the Linux JIT reproducer. Disabling
kernel capture also discards those kernel-mode records; `--show-stats` reports
them as excluded kernel samples.

Perf copies at most 65,528 bytes of user stack per event. A generated frame
larger than that copy can still lose its caller with CPU-clock sampling.
Increasing the sampling rate does not increase the stack copy. Use
`--native-only` with a sufficient `--native-stack-size` for these frames.

!!! tip "DWARF vs. frame pointers in practice"
    Chronon tries DWARF (and Compact Unwind on macOS) first and falls
    back to frame pointers. DWARF is preferred because it provides
    **complete** unwind information for every instruction in a function,
    including the prologue and epilogue where frame pointers aren't yet
    set up or have already been torn down. Frame pointer unwinding only
    works correctly once the prologue has finished executing, and can
    produce wrong results if the thread was interrupted mid-prologue.

    In practice, DWARF handles the vast majority of frames because
    `.eh_frame` (and `__unwind_info` on macOS) is almost universally
    present. Frame pointers help as a fallback for the rare case of code
    that was compiled without any unwind info (very old toolchains or
    hand-written assembly). When frame pointers *are* present alongside
    `.eh_frame`, the DWARF rules are simpler (they just say "CFA = RBP
    + 16, return address at CFA - 8") but produce the same result.

---

## Thread Suspension and `--blocking`

Native unwinding always uses a stop-read-resume cycle: the sampled thread
is stopped, registers and stack memory are read from that frozen state,
and then the thread is resumed. This is required for correctness because
register capture is impossible while a thread is running.

That suspension is automatic when `--native` is enabled. The `--blocking`
flag is a separate consistency control that also exists without native
unwinding (for Python-only sampling).

In other words:

- `--native` implies per-thread suspension for native capture.
- `--blocking` can be used independently for Python-only sampling.
- Combining both is usually redundant because `--native` already suspends
  threads during capture.

For full blocking/non-blocking mechanics and tradeoffs, see
[Blocking vs Non-blocking](blocking-mode.md).

### Native-only threads

Not every thread in a Python process is a Python thread. C extensions,
embedded runtimes, and libraries like OpenBLAS or gRPC create their own
OS threads that are never registered with CPython's interpreter. These
threads have no `PyThreadState` and no Python frames to merge.

When `--native` mode is active, Chronon also samples these **native-only
threads**. Since there is no Python stack to merge, the output is a pure
native stack, identical to what `--native-only` would produce for that
thread. This means the profile can show where time is spent in background
threads created by C extensions, thread pools, or other native code
running inside the process.

---

## Native-only mode

When `--native-only` is passed, Chronon skips all Python-specific logic:
no PyRuntime search, no debug offsets, no Python frame reading, no hybrid
merging. It attaches to the target process using only ptrace (or Mach
ports), reads registers and stack memory, unwinds the native stack, and
resolves symbols. The target is treated as a pure native binary regardless
of whether it happens to be running Python.

This is useful for:

- **Non-Python programs.** Chronon can profile any process, not just
  Python. `--native-only` lets you profile a C++, Rust, or Go program
  the same way. The same ptrace-based machinery works for any
  Linux/macOS process.
- **Interpreter overhead analysis.** When you want to see where CPython
  itself spends time: the eval loop, the garbage collector, the memory
  allocator, object creation, dictionary lookups, without Python function
  names overlaid on top. This gives you a view of the interpreter as a C
  program, which is useful when optimizing CPython itself or
  understanding interpreter overhead.
- **Lower per-sample cost.** Skipping the Python frame read (which
  involves walking a linked list through the target's memory) and the
  hybrid merge step (which involves matching and substituting frames)
  reduces the work done per sample, allowing higher effective sample
  rates.

In this mode, `_PyEval_EvalFrameDefault` appears as a regular native frame
rather than being replaced with Python function names. You'll see the
interpreter's C call stack directly: which internal functions are being
called, how deep the eval loop recurses, and where time is spent in native
code.

---

## Summary

Native profiling adds a complete second dimension to Chronon's output. The
pipeline looks like this:

```mermaid
flowchart TD
    A["Stop the target thread<br/>(ptrace / Mach ports)"] --> B["Read CPU registers<br/>(RIP, RSP, RBP / PC, SP, FP, LR)"]
    B --> C["Read stack memory<br/>(128 KiB from the stack pointer)"]
    C --> P{"Platform"}
    P -->|Linux| R["Resume the target thread"]
    R --> D["Unwind the captured stack<br/>(DWARF / frame pointers)"]
    P -->|macOS| DM["Raw unwind while stopped<br/>(Compact Unwind / DWARF / frame pointers)"]
    DM --> RM["Resume the target thread"]
    D --> E["Resolve symbols<br/>(function names, files, lines)"]
    RM --> E
    E --> F{"--native-only?"}
    F -->|Yes| G["Output native frames only"]
    F -->|No| H["Also read the Python stack<br/>(debug offsets, frame linked list)"]
    H --> I["Merge: replace eval-loop frames<br/>with Python frames"]
    I --> J["Output hybrid profile"]
    G --> J
```

### Platform comparison

| Capability | Linux | macOS |
|------------|-------|-------|
| Process control | ptrace (`SEIZE` + `INTERRUPT`) | Mach task/thread ports |
| Register reading | `PTRACE_GETREGS` | `thread_get_state()` |
| Stack memory reading | `process_vm_readv(2)` | `mach_vm_read_overwrite()` |
| Initial thread discovery | `/proc/<pid>/task/` directory | `task_threads()` |
| New thread detection | Bounded `/proc/<pid>/task/` polling | Polling `task_threads()` |
| Library change detection | `r_debug` / `link_map` chain plus periodic maps reconciliation | `dyld_all_image_infos` timestamp polling |
| Symbol resolution | wholesym (+ local `.build-id` + debuginfod), ELF symbol tables under `functions`, or `.dynsym` only under `dynsym`; unresolved frames use module+offset | wholesym (Mach-O), with module+offset for unresolved frames |
| Thread suspension model | Per-thread `PTRACE_INTERRUPT` | Per-thread `thread_suspend()` |

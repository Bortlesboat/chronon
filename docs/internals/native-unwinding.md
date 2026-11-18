# Native Stack Unwinding

Default capture shows Python functions such as `my_module.process_data`, `json.loads`, and `socket.recv`.
This can hide work inside C extensions or the Python interpreter.
For example, `numpy.dot` can account for 40% of samples without any detail about the C functions inside it.
Native stacks show those functions and the calls between Python code, native libraries, and the kernel.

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
(combination of native and Python stacks).

!!! note "Scope"
    This page covers the `--native` and `--native-only` modes on Linux and
    macOS. The default Python-only mode is documented in
    [Process Lifecycle](process-lifecycle.md#finding-pyruntime).

---

## Two kinds of call stacks

An active Python program has **two call stacks**.
Python records its function calls in interpreter frames.
The CPU also maintains a native call stack for machine code.

### The Python call stack

CPython represents each active Python call with a `_PyInterpreterFrame` structure in process memory.
These frames form a linked list.
Each frame points to its caller.
This produces the stack shown in a Python traceback:

```
File "app.py", line 42, in process_data
File "app.py", line 18, in main
File "app.py", line 5, in <module>
```

Chronon's default mode reads this linked list directly from the target's
memory (see [Process Lifecycle](process-lifecycle.md#finding-pyruntime)). It does not need to
stop the process or interact with it in any special way. It just reads
memory.

### The hardware call stack

The CPU executes **machine code** and tracks calls independently of Python's frame list.
On x86-64, a call stores a return address in a memory region called **the stack**.
The CPU instruction set defines this behavior.

During Python execution, the CPU executes C functions inside the interpreter.
Examples include `_PyEval_EvalFrameDefault`, `PyObject_Call`, and `cfunction_call`.

The hardware stack is where the real execution time is spent. The Python
call stack is an abstraction *on top of it*. Native profiling looks at both.

### Why you need both

The native stack alone does not identify Python functions.
During `process_data`, it can show `_PyEval_EvalFrameDefault`, which evaluates many different Python functions.
Several Python frames can correspond to repeated evaluation frames or tail-call stubs in recent CPython versions.
Python frame data supplies the function names, source files, and line numbers.

Conversely, the Python stack does not know about native code. If your Python
code calls a C extension, all the Python stack shows is the Python function
that made the call. Everything that happens inside the C extension (memory
allocation, system calls, other C function calls) is invisible.

Hybrid capture combines both stacks.
The result shows Python function names and the native functions between them.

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
   will resume when the called function returns.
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

Each return address tells you who the caller was. The saved return addresses identify the complete call chain. That is exactly what stack unwinding does.

### On AArch64 (ARM64)

On AArch64, `BL` (Branch with Link) stores the return address in the **Link Register** (LR, also called x30).
The called function returns with `RET`, which jumps to the address in LR.

Leaf functions make no further calls, so they can retain the return address in LR.
They can return without a stack memory write.
A function that makes another call must preserve its current LR value.
The next `BL` replaces LR with a new return address.
The prologue saves the previous value on the stack, and the epilogue restores it before return.

The AArch64 stack can contain a chain of saved return addresses, as on x86-64.
For the current function, the return address can still be in LR before the prologue saves it.
The unwinder reads LR during initial register capture.
It can use LR for the first frame before it follows saved addresses on the stack.

### The frame pointer chain

Many compilers also maintain a **frame pointer**, a register that points
to a fixed position in the current stack frame. On x86-64 this is **RBP**.
On AArch64 it is **FP** (x29). When a function sets up its stack frame, it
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

Follow this chain to unwind the stack: read the frame
pointer, follow it to the saved frame pointer, read the return address next
to it, repeat. Each step costs exactly two memory reads, which makes it
very fast.

Many x86-64 release builds **omit frame pointers** with `-fomit-frame-pointer`.
The architecture has 16 general-purpose registers.
A dedicated frame pointer leaves one fewer register for other values.
This can force values into memory and slow code with high register pressure.

Without frame pointers, the compiler can use RBP as a general-purpose register.
The unwinder then needs another way to recover callers.
DWARF unwind information supplies the required rules.

!!! info "Frame pointers in system packages"
    Several Linux distributions, such as Fedora and Ubuntu 24.04+, build system packages with `-fno-omit-frame-pointer`.
    This makes profiling easier and faster.
    AArch64 ABI conventions normally preserve frame pointers.

---

## Why we must stop the target

In Python-only mode, Chronon reads memory while target threads remain active (see [Reading another process's memory](process-lifecycle.md#reading-another-processs-memory)).
This works because the Python call stack is stored in heap-allocated structs
that the profiler can read with `process_vm_readv` while the target keeps
running.

Native profiling cannot work this way. The information the profiler needs
(the CPU registers and the stack memory) is fundamentally different:

- **CPU registers are per-thread hardware state.** Another process cannot read them as ordinary memory.
  `process_vm_readv` cannot address the registers inside a CPU core.
  The OS saves register state when it suspends a thread.
  Chronon reads that saved state for native capture.

- **The stack changes constantly.** Calls and returns change return addresses, saved registers, and local variables.
  If the thread executes between memory reads, those reads can produce an inconsistent snapshot.
  Native unwind rules depend on consistent registers, stack memory, and instruction pointers.
  An inconsistent snapshot can produce invalid addresses or an incorrect call stack.

For native capture, Chronon briefly stops the target thread.
It reads a consistent snapshot of the registers and stack, then resumes the thread.
This is the stop-read-resume cycle.

---

## Controlling the target process

The OS provides interfaces to stop, inspect, and resume another process.
GDB and LLDB use the same interfaces for interactive debugger operations.
Chronon uses them to capture registers and stack memory, then resumes the thread.
A shorter suspension reduces the effect on the target.

### On Linux: ptrace

On Linux, process control uses the **ptrace** system call. Chronon uses a
pattern called **seize-once** that is designed for profilers rather than
interactive debuggers:

**1. Seize the threads.**

When native profiling starts, Chronon calls `ptrace(PTRACE_SEIZE)` on each
thread in the target process. This establishes the ptrace relationship while the thread remains active. The target keeps running normally.

!!! info "Why seize instead of attach?"
    The older `PTRACE_ATTACH` sends a `SIGSTOP` to the target, which is
    visible to the process and can interfere with its own signal handling.
    `PTRACE_SEIZE` avoids this: the thread does not receive any signal.
    The profiler can interrupt it on demand later, transparently.

**2. Stop a thread when a sample is needed.**

For each sample, Chronon calls `ptrace(PTRACE_INTERRUPT)` on the thread.
This is a lightweight stop: the thread halts without a signal.
The profiler waits (up to 250 ms) for the stop to take effect.

**3. Read the thread's state.**

While the thread is stopped, the profiler reads its registers and stack
memory (described in the next sections).

**4. Resume the thread.**

`ptrace(PTRACE_CONT)` resumes the thread.
Chronon preserves pending signals, such as a `SIGSTOP` from another process.
It delivers signals when the thread resumes.

!!! tip "Group stops"
    A thread can enter a group stop after signals such as `SIGSTOP` or `SIGTSTP`.
    `PTRACE_CONT` can resume it incorrectly.
    Chronon uses `PTRACE_LISTEN` to preserve the group stop.

**Thread discovery.** Chronon first seizes the leader, then lists the other tasks in `/proc/<pid>/task/`.
During capture, it rescans that directory at most once every 10 ms and seizes new thread IDs.
Each scan sees only the threads present at that instant.
Detach disables discovery before it releases tracees and keeps discovery disabled.

An initial task-directory scan error fails attachment.
During refresh, the scan continues after entry errors and reports a partial failure.
Attached threads remain usable.
Discovery retries at the next scheduled scan.

**Thread state tracking.** Each traced thread is in one of these states:

| State | Meaning |
|-------|---------|
| **Running** | Thread executes normally |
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
thread. `thread_resume(thread_port)` lets it continue. Each thread
maintains a suspend count: suspension increments it and resume decrements it.
The thread can execute only when the count reaches zero.

**4. Read registers.** `thread_get_state()` fills an architecture-specific
register struct (`x86_thread_state64_t` on Intel Macs or
`arm_thread_state64_t` on Apple Silicon). The "flavor" parameter selects
which register set to read. Chronon uses `x86_THREAD_STATE64` or
`ARM_THREAD_STATE64` respectively.

**5. Read memory.** `mach_vm_read_overwrite()` copies memory from the
target task into the profiler's buffer. This is functionally equivalent to
`process_vm_readv` on Linux, a single call that copies a region of the
target's address space without file I/O.

---

## Reading registers

When a thread is stopped, the profiler reads the CPU register state that
it needs for unwinding. Not all registers matter. Only the ones that tell
the unwinder where execution is and how to walk the stack:

### x86-64 registers

| Register | Name | What the unwinder uses it for |
|----------|------|-------------------------------|
| **RIP** | Instruction Pointer | The instruction address at capture time. This is the "top" of the call stack. It tells us which function the thread is currently in. |
| **RSP** | Stack Pointer | The address of the top of the hardware stack. The unwinder starts reading stack memory from here. |
| **RBP** | Base Pointer | When frame pointers are present, this points to the caller's stack frame, forming a linked list. Even when frame pointers are omitted, DWARF unwind rules sometimes reference RBP. |

On Linux, these are read via `ptrace(PTRACE_GETREGS)`, which fills a
`user_regs_struct` with all general-purpose registers. On macOS,
`thread_get_state()` with `x86_THREAD_STATE64` returns the equivalent.

### AArch64 registers

| Register | Name | What the unwinder uses it for |
|----------|------|-------------------------------|
| **PC** | Program Counter | Same role as RIP: the current instruction address. |
| **SP** | Stack Pointer | Same role as RSP: the top of the stack. |
| **FP** (x29) | Frame Pointer | Points to the caller's frame. On AArch64, frame pointers are almost always present (they are part of the standard ABI). |
| **LR** (x30) | Link Register | The return address for the *current* function. On x86-64, a call stores this on the stack. On AArch64, it can remain in LR before the prologue saves it. The unwinder needs this register to handle the first frame correctly. |

!!! warning "Pointer Authentication on Apple Silicon"
    On Apple Silicon, pointers can contain **Pointer Authentication Codes** (PAC) in their upper bits.
    The CPU signs stored pointers and checks them on load to help prevent pointer corruption.
    Those upper bits are not part of the memory address.
    A raw register pointer can therefore need PAC removal before memory access.

    Chronon strips these PAC bits immediately after register capture.
    It reads the `machdep.virtual_address_size` sysctl to determine how
    many bits of the pointer are actual address bits (typically 47), then
    masks off the upper bits. Both the PC (instruction pointer) and LR
    (link register) values are stripped, since both can contain PAC
    signatures. SP and FP are not signed on current hardware.

Chronon converts these registers into an architecture-independent representation.
The rest of the capture pipeline uses that representation:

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

Chronon copies stack bytes from the stack pointer toward higher addresses.
The stack pointer is RSP on x86-64 and SP on AArch64.
The default native stack copy is **128 KiB**.

### On Linux

The default reader uses `process_vm_readv(2)` for native stack memory, Python frames, and metadata.
It copies a requested memory region in one kernel call.
The target thread is already stopped through ptrace during native capture.
`CHRONON_MEMORY_READER=proc-mem` selects `/proc/<pid>/mem` for all these reads.

If the full read fails, Chronon retries one page at a time.
For example, a requested region can extend into an unmapped page.
The fallback reads 4 KiB chunks from the stack pointer until the first unmapped page.

### On macOS

`mach_vm_read_overwrite()` copies memory from the target task into the profiler's buffer in one call.
A read can fail if the requested region extends into unmapped memory.
Chronon then reads 4 KiB chunks until the first failure, as on Linux.

!!! tip "Stack size trade-off"
    A larger snapshot captures deeper call stacks but costs more time per
    sample. 128 KiB is enough for nearly all workloads. Extremely deep
    recursion or functions with very large stack-allocated arrays can need
    more, but this is rare in practice.

---

## Unwinding: reconstructing the call chain

The next step is the **unwind**.
Chronon reads return addresses from the captured snapshot to reconstruct the call chain.

The basic idea is simple: find the return address for the current frame,
which tells you who the caller was. Then figure out what the registers
looked like *in the caller's frame*, and repeat the process. Each iteration
peels back one layer of the call stack.

The unwinder must find the return address and restore the caller's registers. There are two main strategies.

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
    *primary* unwind format on macOS. Most system libraries and
    user-compiled binaries use it instead of (or alongside) `.eh_frame`.
    Compact Unwind encodes common unwind patterns into a single 32-bit
    integer per function, rather than the variable-length bytecode programs
    that DWARF uses. This makes it much faster to look up and decode.

    Chronon uses the framehop crate, which tries `__unwind_info` first on macOS.
    A compact encoding can specify that a function needs DWARF.
    In that case, framehop uses `.eh_frame`.
    Most functions use compact unwind information.
    DWARF handles special cases such as assembly code or unusual prologues.

The `.eh_frame` section contains a table that maps instruction address
ranges to **unwind rules**. The table is organized as a sequence of
**Frame Description Entries** (FDEs), each for a contiguous range of instruction addresses. For each range, the rules describe:

- The return address location. It can be at a stack offset or in a register such as LR on AArch64.
  The location can change during the function's prologue.

- The saved caller registers. For example, a function can save the previous RBX value on its stack.
  The unwind rule identifies that saved value.

- The caller's stack pointer, called the **Canonical Frame Address** (CFA).
  Typical rules define it as `RSP + N` or `RBP + 16`.

These rules are encoded in a compact bytecode format. The "rules" are
really tiny programs in a stack-based virtual machine: instructions like
"the return address is at CFA - 8" or "RBX was saved at CFA - 16". The
unwinder interprets this bytecode to reconstruct the caller's state.

The unwinding loop works like this:

1. Look up the current instruction pointer (RIP/PC) in the `.eh_frame`
   table to find the FDE that covers this address.
2. Execute the FDE's bytecode rules with the current register values
   and stack memory to compute the CFA, the return address, and any
   saved caller registers.
3. Set the "current" state to the caller's values: the instruction
   pointer becomes the return address, the stack pointer becomes the CFA,
   and saved registers are restored.
4. Repeat until no FDE covers the current instruction pointer (typically at `_start` or a thread entry point).

The `.eh_frame_hdr` section contains a sorted index of instruction addresses and FDE offsets.
This permits a binary search for the required unwind rules.
Without the index, the unwinder needs a linear scan of `.eh_frame` for each frame.
Shared libraries can contain thousands of FDEs, so that scan can be expensive.

The default native frame limit is 1024 frames per thread. Set
`--native-max-frames` to change it. Native-only capture retains the recovered
frames and adds `<stack truncated>` at the missing caller boundary when the
frame limit or an unwind error stops the walk. Live dumps and binary replay
preserve this marker even when statistics collection is disabled.

With `--show-stats`, the error counters distinguish a frame limit from a stack
read failure. On Linux, a stack copy that is too small can cause the latter.
Increase `--native-stack-size` and compare the result. A higher sampling rate
does not increase the memory available to unwind an individual sample.

Native-only capture skips Linux kernel workers because they have no user stack.
It counts user-thread capture failures separately from failures during an unwind of captured data.

Chronon uses the **framehop** crate for DWARF-based unwinding and Compact
Unwind on macOS. The suspension boundary differs by platform:

- Linux copies the required register and stack snapshot, resumes the thread,
  and unwinds frames and resolves symbols from that local data.
- macOS buffers an initial stack region but can fall back to Mach task-memory
  reads. It therefore unwinds raw frames while the thread is stopped,
  resumes it, and performs symbolization afterward.

Both paths load symbols and resolve frames outside the suspension window.
Linux also moves the entire frame walk outside that window. macOS retains the
stopped-only raw walk because its fallback reader requires a stable stack.

### Linux JIT code

On 64-bit Linux, the native engine reads the
[GDB JIT interface](https://sourceware.org/gdb/current/onlinedocs/gdb.html/JIT-Interface.html)
for generated names, code ranges and live, relocated `.eh_frame` rules. This supports
`--native`, `--native-only`, `--native-all-threads` and dumps. `--perf` uses
Stackpulse's JIT capture. Both backends demangle names, but neither reads JIT
source locations.

LLVM JITs can use this path when they publish the same registrations.
MCJIT implements the [GDB JIT interface](https://llvm.org/docs/DebuggingJITedCode.html)
for ELF objects.
ORC applications can use
[`ELFDebugObjectPlugin`](https://llvm.org/docs/doxygen/classllvm_1_1orc_1_1ELFDebugObjectPlugin.html)
for GDB registration.
Chronon still needs a discoverable `__jit_debug_descriptor`, runtime code addresses,
and readable, relocated unwind data.
LLVM use alone does not supply these requirements.

Runtimes must publish GDB registrations. For Numba, enable debug information
before compilation, also for a target that Chronon will attach to:

```sh
NUMBA_DEBUGINFO=1 chronon run --native -o profile.svg -- python workload.py
NUMBA_DEBUGINFO=1 chronon run --perf -o profile.svg -- python workload.py
```

Native sampling, dumps and perf recordings share the `stackpulse-jit` registry.
The native module manager supplies Chronon's process-memory reader and installs
accepted symbols and unwind rules. Captured batches retain their symbol identities
when generated code is unregistered or its addresses are reused.

Core-file dumps read saved registrations once, before any thread unwind.
Both `dump --core ... --native` and `dump --core ... --native-only` install captured JIT symbols and relocated unwind rules.
Registry discovery still needs the original executable and shared-library files.

The core must contain the registry, registered ELF images, and runtime unwind data.
Reads can span adjacent core segments.
Missing process bytes do not fall back to on-disk library contents.
Later changes to generated code do not change the saved core.

Registrations are polled at most every 100 ms, except after mapping changes.
The periodic registry check can miss short registrations and rapid address reuse. Unreadable unwind
data can leave generated names available without a complete stack.

Chronon selects software CPU-clock events for `--perf`. Hardware-cycle events
taken in kernel mode can contain inconsistent saved user registers and stack
data, which produced incorrect callers in the Linux JIT reproducer. Without kernel capture, Chronon discards those kernel-mode records. `--show-stats` reports
them as excluded kernel samples.

Perf copies at most 65,528 bytes of user stack per event. A generated frame
larger than that copy can still lose its caller with CPU-clock sampling.
A higher sample rate does not increase the stack copy. Use
`--native-only` with a sufficient `--native-stack-size` for these frames.

!!! tip "DWARF vs. frame pointers in practice"
    Chronon tries DWARF, or Compact Unwind on macOS, before frame pointers.
    DWARF can describe every instruction, such as prologues and epilogues.
    Frame pointers can be unavailable before prologue completion or after epilogue cleanup.
    A sample during those instructions can produce an incorrect stack with frame pointers alone.

    In practice, DWARF handles the vast majority of frames because
    `.eh_frame` (and `__unwind_info` on macOS) is almost universally
    present. Frame pointers help as a fallback for the rare case of code
    that was compiled without any unwind info (very old toolchains or
    hand-written assembly). When frame pointers *are* present alongside
    `.eh_frame`, the DWARF rules are simpler (they just say "CFA = RBP
    + 16, return address at CFA - 8") but produce the same result.

---

## Thread Suspension and `--blocking`

Chronon's ptrace and Mach native capture paths use a stop-read-resume cycle.
They suspend the thread, read registers and stack memory, then resume it.
This supplies the consistent snapshot that the unwinder needs.

That suspension is automatic when `--native` is enabled. The `--blocking`
flag is a separate consistency control that also exists without native
unwinding (for Python-only sampling).

In other words:

- `--native` implies per-thread suspension for native capture.
- Use `--blocking` independently for Python-only sampling.
- Both options together are usually redundant because `--native` already suspends
  threads during capture.

For full blocking/non-blocking mechanics and tradeoffs, see
[Blocking vs Non-blocking](blocking-mode.md).

### Native-only threads

Not every thread in a Python process is a Python thread. C extensions,
embedded runtimes, and libraries like OpenBLAS or gRPC create their own
OS threads that are never registered with CPython's interpreter. These
threads have no `PyThreadState` and no Python frames to merge.

Use `--native --native-all-threads` to include these **native-only threads**.
They have no Python stack, so Chronon produces a native stack as in `--native-only` mode.
This shows work in extension threads, thread pools, and other native code inside the process.

---

## Native-only mode

`--native-only` skips Python runtime discovery, debug offsets, Python frame reads, and hybrid stack integration.
Chronon attaches through ptrace or Mach ports, captures registers and stack memory, then unwinds and resolves native frames.
It treats the target as a native executable, even if that target also executes Python.

This is useful for:

- **Non-Python programs.** Use `--native-only` for C++, Rust, Go, or other native executables on Linux or macOS.

- **Interpreter overhead analysis.** Inspect CPython's evaluation loop, garbage collector, allocator, object creation, and dictionary lookups as native functions.
  Python frame replacement does not hide these calls.

- **Lower per-sample cost.** Native-only capture skips Python frame reads and hybrid stack integration.
  This reduces work per sample and can increase the achieved sample rate.

In this mode, `_PyEval_EvalFrameDefault` appears as a native frame.
The output shows interpreter C functions, evaluation loop depth, and time in native code.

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
| Symbol resolution | wholesym (+ local `.build-id` + debuginfod), ELF symbol tables under `functions`, or `.dynsym` only under `dynsym`. Unresolved frames use module+offset | wholesym (Mach-O), with module+offset for unresolved frames |
| Thread suspension model | Per-thread `PTRACE_INTERRUPT` | Per-thread `thread_suspend()` |

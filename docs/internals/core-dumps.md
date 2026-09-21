# Core Dump Analysis

When a Python process crashes, the operating system can preserve a
snapshot of its entire memory in a file called a **core dump**. Chronon
can open this file and extract the same Python stack traces (and
optionally native C/C++/Rust frames) that it would collect from a
running process, enabling post-mortem debugging long after the process
has died.

This page explains the concepts behind core dump analysis: what a core
dump actually contains, why analyzing one is fundamentally different from
profiling a live process, and how Chronon bridges that gap so that the
same introspection engine works in both cases. For operational usage, see
[Guide: How to analyze a core dump](../guide/how-to.md#how-to-analyze-a-core-dump).

!!! note "Scope"
    This page covers analyzing core dumps from **Linux** systems. Core
    dump analysis relies on ELF-specific structures and kernel notes that
    are not available on macOS or other platforms.

---

## What is in a core dump?

A core dump is an ELF file, the same format used for executables and
shared libraries on Linux. But instead of containing code and data laid
out for the loader, it contains a snapshot of a process's memory and
metadata about its threads.

### Memory segments

The bulk of the core file is **memory segments** (ELF `PT_LOAD`
entries). Each one records a region of the process's virtual address
space: the virtual address where it was mapped, its size, and the
actual bytes that were there at the time of the dump.

When a process is running, its address space is divided into many
regions: the main executable's code and data, the heap, the stack for
each thread, memory-mapped files, shared libraries, and anonymous
mappings. The kernel walks these regions and writes each one into the
core file as a segment. Later, when a tool wants to read "address
`0x7f3a00012000`" from the dead process, it searches these segments to
find which one contains that address and reads the corresponding bytes
from the file.

Not all regions make it into the core file. The kernel applies a filter
(controlled by `/proc/<pid>/coredump_filter`) that decides which
mappings to include. By default, it includes private and shared writable
pages (heap, stack, mutable data) but may **omit read-only file-backed
pages** like the `.text` and `.rodata` segments of shared libraries.
The rationale is that these pages are identical to what's on disk in
the original library files, so including them would just bloat the core
file. This optimization is important for Chronon and is discussed in
detail in [Reading missing pages from disk](#reading-missing-pages-from-disk).

### Metadata notes

In addition to memory, the kernel attaches structured metadata to the
core file as **ELF notes**. These are typed blobs of data that describe
the process's state at a level above raw memory. The three that Chronon
uses are:

**`NT_PRSTATUS`** -- one per thread. Each contains the CPU register
state of that thread at the moment the core was written: the instruction
pointer (where the thread was executing), the stack pointer (where the
top of the stack was), the frame pointer (used for stack walking), and
other general-purpose registers. The thread's ID is also included. This
note is essential for native unwinding, because you cannot walk a call
stack without knowing where it starts.

**`NT_AUXV`** -- the auxiliary vector. When the kernel launches a
process, it passes an array of key-value pairs to the dynamic linker
with information about the execution environment: page size, entry
point, and critically, the location of the program header table in
memory. Chronon uses three entries from this vector (`AT_PHDR`,
`AT_PHNUM`, `AT_PHENT`) to find the program header table inside the
core dump's memory, which is the first step toward discovering shared
libraries via the rendezvous structure (explained below).

**`NT_FILE`** -- a kernel-generated list of every file-backed memory
mapping. Each entry records a virtual address range, a file offset, and
the path to the backing file. This is essentially the same information
as `/proc/<pid>/maps`, preserved in the core file for tools that need
it after the process is gone.

---

## Using it

```bash
# Python-only stacks from a core file
chronon dump --core /path/to/core

# Hybrid Python + native (C/C++/Rust) stacks
chronon dump --core /path/to/core --native

# Native stacks, including processes without Python
chronon dump --core /path/to/core --native-only
```

Both native modes read saved [GDB JIT registrations](native-unwinding.md#linux-jit-code)
for generated function names and unwind rules. The registered objects and their
runtime unwind data must be present in the core.

The `--lib-method` flag controls how shared libraries are discovered in
the core file:

| Method | Description |
|--------|-------------|
| `auto` (default) | Try rendezvous first, fall back to `NT_FILE` |
| `rendezvous` | Use the dynamic linker's `r_debug` structure |
| `nt-file` | Use the kernel's `NT_FILE` note |

!!! warning "Library files must be present"
    The core file alone does not contain enough information for analysis.
    The original shared libraries (libpython, libc, extension modules)
    must still be present on disk at their original paths. Chronon needs
    to read ELF section headers from these files to locate `_PyRuntime`,
    and DWARF unwind tables to walk native stacks. If the core file came
    from a container or a different machine, the library files from that
    environment must be accessible at the same paths.

---

## Opening the core file

When Chronon opens a core file, the first challenge is dealing with its
size. Core dumps from real Python applications can easily be several
gigabytes, far too large to read entirely into memory. Instead, Chronon
**memory-maps** the file: the operating system makes the file's contents
accessible as if they were in memory, but only loads pages on demand as
they're actually accessed. This means a 4 GB core file can be opened
instantly, and Chronon only touches the parts it needs.

After mapping the file, Chronon validates the ELF header. The file must
be marked as `ET_CORE` (ELF type 4), which distinguishes it from
regular executables and shared libraries. A file that isn't a core dump
is rejected immediately with a clear error message.

The final step is building an index of the memory segments. Chronon
extracts all the `PT_LOAD` entries from the ELF program headers and
sorts them by virtual address. This sorted list is the bridge between
the dead process's address space and the bytes in the core file: when
Chronon needs to read an address, it binary-searches this list to find
which segment contains it, then computes the file offset and reads the
bytes from the memory-mapped file.

At this point, Chronon has a working memory reader for the dead process.
Any address that was part of the process's address space can be read,
subject to whether the kernel included it in the dump. But Chronon
doesn't yet know *where* to read -- it doesn't know where Python's data
structures are. That requires discovering the loaded libraries first.

---

## Discovering shared libraries

When profiling a live process, Chronon reads `/proc/<pid>/maps` to find
out which libraries are loaded and where. That pseudo-file is maintained
by the kernel for running processes and disappears when the process
exits. For a dead process, there is no `/proc` entry. Chronon must
recover the same information from structures preserved inside the core
dump itself.

There are two independent mechanisms for this. Each has strengths, and
Chronon supports both.
For symbol resolution internals used after discovery, see
[Modules and Symbols](modules-and-symbols.md).

### Method 1: The rendezvous structure

Every dynamically linked process on Linux contains a small but critical
data structure maintained by the dynamic linker (`ld-linux.so`): the
**rendezvous structure**, known in the ELF specification as `r_debug`.
It exists so that debuggers can find the list of loaded shared libraries
at runtime. The dynamic linker updates it every time a library is loaded
or unloaded via `dlopen` / `dlclose`.

At its core, `r_debug` contains a pointer to the head of a **linked
list** (the `link_map` chain). Each node in this list represents one
loaded shared library and records two things: the library's **name**
(as a string pointer into the process's memory) and its **load bias**
(the difference between the address the library was linked to use and
the address where ASLR actually placed it). By following the linked list
from head to tail, a tool can enumerate every library in the process.

The challenge is finding `r_debug` in the core dump in the first place.
It's not at a fixed address -- ASLR randomizes everything. Chronon
reaches it through a chain of well-known ELF structures that are
preserved in the core's memory:

```
NT_AUXV note
  ├─ AT_PHDR  → program header table address in core memory
  ├─ AT_PHNUM → number of program headers
  └─ AT_PHENT → size of each header
       │
       ▼
Program headers (read from core memory)
  └─ PT_DYNAMIC segment
       │
       ▼
Dynamic section entries
  └─ DT_DEBUG → pointer to r_debug
       │
       ▼
r_debug
  └─ r_map → head of link_map linked list
       │
       ▼
link_map → link_map → link_map → ...
  (base address, name, next)
```

Starting from the `NT_AUXV` note (which the kernel always writes to the
core file), Chronon reads the location of the program header table from
the auxiliary vector entries `AT_PHDR`, `AT_PHNUM`, and `AT_PHENT`. It
then reads the program headers from the core dump's memory to find the
`PT_DYNAMIC` segment, which contains the process's dynamic linking
information. Among those entries is `DT_DEBUG`, a pointer that the
dynamic linker fills in at startup to point to the `r_debug` structure.
From there, `r_map` leads to the linked list of loaded libraries.

Chronon walks this chain with two safety measures: cycle detection (if a
`next` pointer loops back to a previously seen node, the walk stops) and
an entry cap (if the chain exceeds 4096 entries, something is corrupted
and the walk is abandoned).

One important characteristic of rendezvous entries is that they are
**per-library**, not per-mapping. A shared library typically has several
memory mappings (one for executable code, one for read-only data, one
for writable data, sometimes a guard page between them), but the
rendezvous linked list has just one entry per library with a single base
address. This means Chronon doesn't get precise address ranges -- it
only knows the base. When it later needs to map an address back to a
file offset, it must open the on-disk ELF file and consult its load
segments to figure out which part of the library the address falls in.

### Method 2: NT_FILE

The `NT_FILE` note takes a completely different approach. Instead of
reconstructing the library list from the dynamic linker's own data
structures, it uses a list that the **kernel** writes directly into the
core file. When creating a core dump, the kernel walks the process's
memory mappings (the same data it exposes via `/proc/<pid>/maps`) and
records every file-backed mapping as an entry in the `NT_FILE` note.

Each entry contains:

| Field | Description |
|-------|-------------|
| `start` | Start address in the process's virtual address space |
| `end` | End address (exclusive) |
| `page_offset` | File offset (in pages) into the backing file |
| `path` | Null-terminated filesystem path |

This gives **per-mapping granularity**. Each entry corresponds to a
single memory-mapped region -- one code segment, one read-only data
segment, one writable data segment -- with its own precise file offset.
This makes address-to-file-offset computation straightforward:
`file_offset = (addr - start) + (page_offset * page_size)`.

Because `NT_FILE` comes from the kernel rather than from data structures
in the process's own memory, it is inherently more reliable. If the
process's heap was corrupted before the crash (which is often exactly why
it crashed), the rendezvous linked list might be garbled, but `NT_FILE`
will still be intact. The downside is that `NT_FILE` is not universally
available: very old kernels don't write it, and some core dump filters
may omit it.

### Why both?

The rendezvous path follows the dynamic linker's own bookkeeping and
works even when `NT_FILE` is absent. It's the same mechanism that GDB
has relied on for decades. `NT_FILE` is newer, simpler, and more robust
against memory corruption, but it isn't always present.

The `auto` mode tries rendezvous first. If it succeeds, the library list
is built from the linked list. If it fails for any reason (corrupted
memory, missing `DT_DEBUG`, unreadable addresses), Chronon silently
falls back to `NT_FILE`. This two-pronged approach maximizes
compatibility across different kernel versions, core dump configurations,
and crash scenarios.

---

## Finding Python

Once the shared library list is built, Chronon searches it for the
Python binary. This is the same search it performs for live processes,
adapted for the different input.

Python can be built in two ways. In a **statically linked** build, the
Python interpreter is a single large executable that contains all of
CPython's code. In a **dynamically linked** build (the more common
case), the executable is a small launcher that links against
`libpython3.so`, which contains the actual runtime. Chronon handles both
by looking for entries whose filename contains `"python"` (matching the
executable) or `"libpython"` (matching the shared library). The first
match becomes the Python binary path used for the next step.

---

## Locating _PyRuntime in a core file

`_PyRuntime` is CPython's master control block, the single structure
from which all interpreter state, thread state, and frame data is
reachable. Finding it is the critical step that unlocks everything else.
The [Process Lifecycle](process-lifecycle.md#finding-pyruntime) page describes how this
works for live processes. In a core file, the conceptual approach is the
same but the mechanics differ.

For a live process, Chronon reads `/proc/<pid>/maps` to find which
files are loaded and at what addresses, then opens those files on disk
to look for the `.PyRuntime` section. For a core file, the shared
library list built in the previous step plays the same role that
`/proc/<pid>/maps` did: it tells Chronon which file contains Python and
where it was loaded.

The steps are:

1. **Open the Python binary on disk.** Not from the core dump -- the
   on-disk file is needed because it contains ELF section headers that
   the core dump doesn't preserve. Section headers describe the
   internal layout of the binary: where each named section starts and
   how large it is.

2. **Find the `.PyRuntime` section.** CPython defines a custom ELF
   section that holds the runtime state structure. The section header
   gives the section's address as it appears in the unloaded binary.

3. **Compute the load bias.** Because of ASLR, the binary wasn't loaded
   at the address it was linked for. The load bias is the offset between
   where the binary expected to be loaded and where it actually ended up.
   How this is computed depends on how the library was discovered:

      - From the **rendezvous** linked list: the base address in each
        entry *is* the load bias. The dynamic linker stores it directly.
      - From **NT_FILE**: the load bias is derived from the mapping's
        start address, file offset, and the matched load segment in the
        on-disk ELF.

4. **Final address: `load_bias + section_address`.** This gives the
   actual address of `_PyRuntime` in the dead process's memory, which
   Chronon can now read from the core dump.

From this point on, everything proceeds exactly as it does for a live
process. Chronon reads the debug offsets from `_PyRuntime`, validates
the magic cookie, extracts the Python version, and walks the chain of
interpreters, threads, and frames to build the call stacks. The only
difference is that each memory read is serviced by the core file instead
of a system call into a live process.

---

## The memory abstraction

This is the architectural insight that makes core dump analysis
possible without duplicating any of the Python introspection code.

All of Chronon's stack-walking logic -- finding interpreters, traversing
thread lists, reading frame chains, decoding code objects, extracting
function names from Python string objects, parsing line number tables --
is written against an **abstract memory interface**. This interface has
a single essential operation: "read N bytes at address X."

For a live process, this operation is implemented with a system call
(`process_vm_readv` on Linux, `mach_vm_read_overwrite` on macOS) that
copies bytes from the target's address space. For a core file, the
same operation is implemented by searching the sorted memory segments,
computing a file offset, and reading bytes from the memory-mapped core
file.

The profiler doesn't know or care which implementation is behind the
interface. It follows pointers, reads structures, and decodes data using
the exact same code in both cases. When CPython adds a new field to a
struct or changes a layout, the fix is made once and works for live
profiling and core dump analysis alike.

This design also explains why core dump analysis "just works" for new
Python versions without special effort: the version-specific knowledge
lives in the debug offsets parsing and frame-walking code, which is
shared. The core dump code only needs to get the memory reading right.

!!! note "Writes are rejected"
    Writes to a core file always return an error. Core files are
    read-only snapshots -- there is no process to modify. This means
    features that require writing to the target (like injecting markers)
    are not available for core files.

---

## Reading missing pages from disk

This is one of the subtler aspects of core dump analysis, and it's
worth understanding in detail because it explains why Chronon requires
the original library files to be present on disk.

When the kernel creates a core dump, it doesn't blindly copy every
mapped page into the file. Pages that are backed by a file on disk and
have not been modified (i.e., they're still identical to what's in the
file) can be omitted. The kernel knows these pages can be recovered by
reading the original file. This primarily affects:

- **Executable code** (`.text` segments): the machine code of shared
  libraries. It's mapped read-only and execute-only from the `.so`
  files.
- **Read-only data** (`.rodata` segments): constant data like string
  literals, jump tables, and type information.
- **DWARF sections**: debug information and unwind tables that are
  mapped from the library files.

This means that large parts of the address space that the profiler needs
to read -- particularly the parts that contain CPython's compiled code,
the code object metadata, and the ELF unwind tables needed for native
stack walking -- **may not be present in the core dump at all**.

When a memory read fails because the address falls in an omitted region,
Chronon doesn't give up. Instead, it falls back to reading from the
**original library file on disk**. The logic works as follows:

1. Chronon looks up which shared library the address belongs to, using
   the library list built during discovery.

2. It computes the corresponding offset within the library file. For
   per-mapping entries (from `NT_FILE`), this is a simple calculation
   using the mapping's start address and file offset. For per-library
   entries (from the rendezvous structure), Chronon opens the on-disk
   ELF file and searches its load segments to find the right one.

3. It reads the bytes from the library file at the computed offset.

Library files that have been opened are cached so that repeated reads
into the same library don't incur the cost of re-opening and re-parsing
the ELF headers. In practice, most fallback reads hit a small number of
libraries (libpython and a handful of extension modules), so the cache
stays small.

This fallback mechanism is why the original library files must be
present and accessible. Without them, Chronon cannot read the data that
the kernel chose not to include in the core dump. If you're analyzing a
core file from a container or a different machine, you need to ensure the
library files from that environment are available at their original paths.

---

## Native unwinding from core files

When `--native` is passed, Chronon reconstructs not just the Python call
stack but the full native (C/C++/Rust) call stack for each thread. This
shows the complete picture: Python frames interleaved with the C
functions that implement them, extension module code, and system library
calls.

Native unwinding from a core file faces a unique challenge compared to
live profiling. For a live process, the unwinder can ask the operating
system for a thread's register state (via `ptrace` on Linux, thread
state APIs on macOS) and read the thread's stack memory via system
calls. For a core file, both of these must be extracted from the file
itself.

### Thread register state

The starting point for unwinding any call stack is the CPU register
state: where was the thread executing, and where was its stack? The
kernel preserves this in `NT_PRSTATUS` notes, one per thread. Each note
contains the full set of general-purpose registers at the moment the
core was written.

Chronon extracts the registers it needs for stack walking:

| Architecture | Registers | Purpose |
|---|---|---|
| x86_64 | RIP, RSP, RBP | Instruction pointer, stack pointer, frame pointer |
| aarch64 | PC, SP, FP, LR | Program counter, stack pointer, frame pointer, link register |

The thread ID is also embedded in the note, which lets Chronon correlate
each native thread with the corresponding Python thread state discovered
during the Python stack walk.

### Stack memory

With the registers in hand, the unwinder needs to read the thread's
stack memory to follow frame pointers and return addresses up the call
chain. For live processes, this is done with system calls that copy
bytes from the target's address space. For core files, the same memory
abstraction is used: stack addresses are read through the core file's
memory interface, which resolves them against the core dump's segments.
If a stack page was omitted from the core dump (uncommon for stack
memory, but possible), the disk fallback provides it.

The unwinder doesn't know or care that it's reading from a file instead
of a live process. It calls "read 8 bytes at address X" and gets bytes
back. The fact that those bytes come from a memory-mapped file rather
than a system call is invisible to it.

### Unwind tables

To walk a native call stack, the unwinder needs to know how each
function's stack frame is laid out: how many bytes it pushed, where it
saved the return address, whether it uses a frame pointer or not. This
information is encoded in **DWARF unwind tables** (`.eh_frame` and
`.debug_frame` sections) within each shared library's ELF file.

Chronon builds these unwind tables from the shared library list,
creating one unwind module per memory mapping. The two kinds of library
entries are handled differently:

- **Per-mapping entries** (from `NT_FILE`): each entry already has
  precise address ranges, so one unwind module is created per mapping
  with base addresses computed from the corresponding load segment.

- **Per-library entries** (from the rendezvous structure): each library
  is expanded into multiple unwind modules, one per load segment in the
  on-disk ELF, with addresses derived from the load bias.

After the unwind tables are built, the unwinder walks each thread's
stack using the same DWARF-based frame unwinding engine used for live
profiling. Symbolization (resolving raw instruction addresses to
function names, source files, and line numbers) also works the same way,
reading debug information from the on-disk library files.

---

## Putting it all together

```mermaid
flowchart TD
    A["chronon dump --core /path/to/core"] --> B["Open and memory-map core file<br/>Validate ELF header, index memory segments"]
    B --> C{"Library discovery<br/>(--lib-method)"}
    C -->|rendezvous| D["NT_AUXV → program headers → PT_DYNAMIC<br/>→ DT_DEBUG → r_debug → link_map chain"]
    C -->|nt-file| E["Parse NT_FILE note<br/>(start, end, offset, path)"]
    C -->|auto| D
    D -->|failure| E
    D --> F["Shared library list"]
    E --> F
    F --> G["Find Python binary<br/>(libpython or python executable)"]
    G --> H["Open ELF on disk<br/>Find .PyRuntime section<br/>Compute load bias"]
    H --> I["Read _PyRuntime from core memory<br/>Parse debug offsets"]
    I --> J["Walk interpreters → threads → frames"]
    J --> K{"--native?"}
    K -->|no| L["Print Python-only stacks"]
    K -->|yes| M["Extract per-thread registers from NT_PRSTATUS<br/>Build unwind tables from shared libraries<br/>Unwind native frames"]
    M --> N["Merge Python + native frames"]
    N --> O["Print hybrid stacks"]
```

---

## Limitations

- **Linux only.** Core dump analysis requires ELF core files with
  `NT_PRSTATUS`, `NT_AUXV`, and `NT_FILE` notes. These are
  Linux-specific. macOS uses a different core dump format that Chronon
  does not currently support.

- **Libraries must be on disk.** The original shared libraries must
  exist at their original paths (or the paths recorded in `NT_FILE`).
  If you're analyzing a core file from a container, you need to mount
  or copy the container's filesystem so that the libraries are
  accessible. A mismatch between the core file and the library files
  (e.g., the library was updated after the crash) will produce incorrect
  results or errors.

- **No process modification.** Core files are frozen snapshots. Chronon
  cannot write to them, which means features that require modifying the
  target are not available.

- **Single snapshot.** A core dump captures one moment in time. There is
  no repeated sampling, no timeline, no flame chart. You get one stack
  trace per thread, representing the exact state at the instant the
  process died (or was manually dumped). This is a debugging tool, not a
  profiling tool -- but it answers the question that matters most after a
  crash: "what was the process doing when it died?"

## See also

- [Guide: How-To Guides](../guide/how-to.md#how-to-analyze-a-core-dump)
- [Guide: CLI Reference](../guide/cli-reference.md)
- [Native Stack Unwinding](native-unwinding.md)
- [Modules and Symbols](modules-and-symbols.md)

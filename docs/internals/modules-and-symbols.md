# Modules and Symbols

After [unwinding the hardware call stack](native-unwinding.md), the
profiler has a list of raw instruction addresses. Two steps remain before
these become useful: figuring out which binary each address belongs to
(module discovery), and mapping addresses to human-readable function
names, source files, and line numbers (symbol resolution). This page
covers both.

Once addresses are resolved, the native stack is ready for
[hybrid merging](hybrid-merging.md) with the Python stack.

---

## Knowing which binary each address belongs to

A running process has dozens of shared libraries loaded: libc, libpthread,
libpython, your C extensions, the dynamic linker itself. Each library
occupies a different range of memory addresses, and each has its own
`.eh_frame` section with its own unwind rules. When the unwinder encounters
an instruction address like `0x7f3a0e234567`, it needs to know which
library that address falls in so it can look up the correct `.eh_frame`
data.

This is the job of **module discovery**.

### Initial discovery

On Linux, Chronon reads `/proc/<pid>/maps`, which lists every memory
mapping in the target process:

```
7f3a0e200000-7f3a0e400000 r-xp 00001000 08:01 1234  /usr/lib/libc.so.6
7f3a0e800000-7f3a0e900000 r-xp 00000000 08:01 5678  /usr/lib/libpython3.12.so
```

For each unique file path, Chronon opens the on-disk ELF binary and
extracts the sections needed for unwinding:

| Section | Purpose |
|---------|---------|
| `.eh_frame` | DWARF unwind rules (Call Frame Information) |
| `.eh_frame_hdr` | Sorted address index for binary search into `.eh_frame` |
| `.text` | Executable code range (for validating addresses) |
| `.got` | Global Offset Table (used by some DWARF expressions) |
| `PT_LOAD` segments | Memory layout for address translation |

Kernel pseudo-mappings (`[heap]`, `[stack]`, `[vdso]`) are skipped.

On macOS, Chronon uses the **`dyld_all_image_infos`** structure, which the
dynamic linker (`dyld`) maintains in the target process's memory. Chronon
obtains its address via `task_info(TASK_DYLD_INFO)`, then reads the image
info array, a list of `dyld_image_info` entries, each containing a load
address and a file path pointer. For each entry, Chronon reads the path
string from the target's memory, opens the corresponding Mach-O binary on
disk, and extracts the equivalent Mach-O sections: `__unwind_info`
(Compact Unwind, the primary unwind format on macOS), `__eh_frame`
(DWARF, used as fallback), `__text`, `__stubs`, `__stub_helper`, and
`__got`. Fat (universal) binaries are handled by selecting the slice
matching the current architecture. This is the same mechanism used for
[change detection](#detecting-newly-loaded-libraries) below.

### Address translation: SVMA and AVMA

There is a subtlety that the unwinder must handle when working with
`.eh_frame` data. The addresses stored in the binary file are **static**:
they reflect where the binary's code *would* be if loaded at its
preferred base address. But due to ASLR (Address Space Layout
Randomization), the OS loads the binary at a random address that changes
every run. The actual address of a function in one run will be different
from its address in the next run, and different from what the binary file
says.

This means there are two address spaces the unwinder must translate
between:

- **SVMA** (Static Virtual Memory Address): the address as it appears
  in the on-disk binary file. This is what the `.eh_frame` rules and
  symbol tables reference.
- **AVMA** (Actual Virtual Memory Address): the address in the running
  process. This is what the instruction pointer (RIP/PC) contains.

When the unwinder reads RIP and gets `0x7f3a0e234567`, it needs to
subtract the ASLR offset to get the SVMA that `.eh_frame` uses. When
the symbol resolver gets an SVMA from a symbol table, it needs to add
the offset to compare it with live addresses. The translation is:

```
AVMA = SVMA - base_svma + base_avma
```

Where `base_svma` is the page-aligned address of the first `PT_LOAD`
segment in the ELF file (the address the linker assigned), and `base_avma`
is the actual load address from `/proc/<pid>/maps` (the address the OS
chose). Chronon computes this mapping for every loaded module at startup
and updates it when new libraries are loaded.

### Detecting newly loaded libraries

Programs that use `dlopen()` load new shared libraries at runtime, after
Chronon has already scanned the initial set of mappings. The unwinder must
detect these changes, or it will encounter addresses it can't unwind.

On Linux, Chronon monitors the **`r_debug` rendezvous structure**, a data
structure the dynamic linker maintains specifically for debuggers and
profilers. Here's how it works:

**Finding `r_debug`.** At startup, Chronon parses the main executable's ELF
headers: it finds the `PT_DYNAMIC` segment, scans it for a `DT_DEBUG`
entry, and reads the `r_debug` struct from the address stored there.

**The `link_map` chain.** The `r_debug` struct contains a pointer (`r_map`)
to the head of a **doubly-linked list** of `link_map` entries, one per
loaded shared library. Each entry contains the library's base address
(`l_addr`) and file path (`l_name`):

```mermaid
flowchart LR
    A["r_debug<br/>r_map →"] --> B["libc.so<br/>l_addr, l_name"]
    B -->|l_next| C["libpython.so<br/>l_addr, l_name"]
    C -->|l_next| D["mylib.so<br/>l_addr, l_name"]
    D -->|l_next| E["NULL (tail)"]
```

**Change detection.** Chronon records the **tail** of the chain (the last
entry where `l_next == NULL`). On subsequent samples, it checks whether the
tail's `l_next` has become non-NULL. If it has, a new library was loaded.
Chronon walks the new entries, loads their `.eh_frame` data, and updates
the tail pointer.

**Safety.** The `r_state` field in `r_debug` indicates whether the linker
is currently modifying the chain:

| State | Meaning |
|-------|---------|
| `RT_CONSISTENT` (0) | Safe to read the chain |
| `RT_ADD` (1) | `dlopen()` in progress; chain is being modified |
| `RT_DELETE` (2) | `dlclose()` in progress; chain is being modified |

Chronon only reads the chain when `r_state` is `RT_CONSISTENT`, avoiding
inconsistent reads of a partially updated list.

**On macOS**, Chronon uses the same `dyld_all_image_infos` structure
described above for initial discovery, but now monitors it for changes.
The structure includes a field called **`infoArrayChangeTimestamp`** (a
monotonically increasing counter that `dyld` increments whenever a library
is loaded or unloaded). On each sample, Chronon reads this single 8-byte
field and compares it to the previously cached value. If the timestamp has
changed, Chronon re-reads the full image info array, diffs it against the
known set of modules, and loads unwind data for any newly added libraries.

For older `dyld` versions (before version 14 of the info struct), the
timestamp field may not be available. In that case, Chronon falls back to
comparing the `infoArrayCount` against the number of known modules, less
precise but still effective.

This polling approach is lightweight (a single 8-byte remote memory read
per sample to check the timestamp) and reliable. Unlike Linux's `r_debug`,
there is no linked list to walk and no `r_state` to check; `dyld`
updates the timestamp atomically.

---

## Symbol resolution: turning addresses into names

After unwinding, the profiler has a list of instruction addresses: numbers
like `0x7f3a0e234567`. These are not useful to a human. The next step is
**symbol resolution**: mapping each address to a function name, source
file, and line number.

### How symbols work

When a compiler generates machine code, it (optionally) records a mapping
from address ranges to function names. This mapping is stored in the
binary's **symbol table**, the `.symtab` section for statically linked
symbols and `.dynsym` for dynamically linked (exported) symbols. A symbol
table entry contains the function name, its starting address, and its size.
So an entry might say "the function `process_data` starts at address
`0x1000` and is 256 bytes long". Given an instruction address, the profiler
finds the symbol whose address range contains it and reports that function
name.

Symbol tables give you function names, but not source locations. For that,
the compiler must be invoked with the `-g` flag, which produces **DWARF
debug info**: additional sections (`.debug_info`, `.debug_line`,
`.debug_abbrev`, etc.) that map instruction addresses to source file paths,
line numbers, and even column numbers. The `.debug_line` section is
essentially a compressed table that says "instructions at addresses `0x1000`
through `0x1003` correspond to line 42 of `app.c`".

With full debug info, the profiler can also resolve **inlined functions**.
When the compiler inlines a function call, the called function's code is
copied directly into the caller; there is no `CALL` instruction and no
separate stack frame. At the machine level, it looks like a single
function. But the DWARF debug info records the inlining relationship, so
the profiler can report that address `0x1234` is really `inner_function`
inlined into `outer_function`, even though only `outer_function` appears
in the symbol table.

The complication is that many production binaries are **stripped**: the
debug info (and sometimes even the full symbol table) is removed to reduce
file size and deployment weight. A stripped binary might have `.dynsym`
(which is needed by the dynamic linker and can't be removed) but not
`.symtab` or any `.debug_*` sections. In that case, the profiler can
still resolve *exported* functions (like `malloc` or `PyObject_Call`) but
not internal functions, and it won't have source file or line information.
To get full symbols for stripped binaries, the profiler needs to find the
debug info somewhere else.

### Return address adjustment

There is one subtle but important detail in how addresses are symbolized.
When the unwinder extracts a return address from the stack, that address
points to the instruction *after* the `CALL`, the place where execution
will resume when the called function returns. But for symbol resolution,
we want the function that *made* the call, not the function that will
execute next (which could be a different function entirely if the call was
the last instruction in a basic block). So Chronon subtracts 1 from every
return address before looking it up in the symbol table. The one exception
is the topmost frame (the instruction pointer from the registers), which
points to the currently executing instruction and doesn't need adjustment.

### Symbolization backends

On Linux, full symbolization first looks for a prebuilt **GSYM** sidecar. The
reader memory-maps the file and uses caller-owned lookup scratch space. Chronon
interns mapped names and paths, and shares the reader between subprocess
symbolizers. Weak cache entries release it with the last image state.

After installed sidecars, Chronon checks a per-user GSYM cache keyed by Build ID.
This lookup is always enabled in full symbolization mode. On a miss, Chronon
keeps using DWARF. `--with-gsym` or `CHRONON_WITH_GSYM=true` also queues the
image for background conversion. The scheduler runs one converter child at
niceness 19 with CPU, memory, output-size, and core-dump limits. The child
streams into `gsym-cache`, which checks the file and Build ID before publishing
it. Conversion and cache pruning stay outside the profiler process.

Publication increments a process-wide generation. A symbolizer checks that
integer at the start of each batch and evicts matching DWARF results after it
changes. The next lookup maps an open cache file, which remains valid if pruning
unlinks it.

The cache root follows this priority chain: `CHRONON_GSYM_CACHE_DIR` at runtime,
`CHRONON_DEFAULT_GSYM_CACHE_DIR` baked in at build time, then the XDG cache
location. The standard build sets the build-time default to
`/usr/lib/debug`, matching the organization-specific debug root.

If no usable GSYM file exists, Chronon uses the **wholesym** crate. wholesym is
also the symbolization backend on macOS. Its symbol manager handles binary
parsing, DWARF debug info, debuginfod, and inline frames through one async API.
Chronon wraps it in a dedicated single-threaded runtime so synchronous profiler
code can call it without requiring async elsewhere.

The basic resolution flow is the same on both platforms: translate the
address to the form the backend expects (SVMA on Linux, relative offset
on macOS), load or look up the symbol map for the module, and query it
for the function name, source file, line number, and any inlined
frames. When inline
expansion is enabled (the default), a single address can resolve to
multiple frames representing the full inline chain: `inner_fn` inlined
into `middle_fn` inlined into `outer_fn`, each with its own source
location.

#### Symbol maps and lazy loading

wholesym organizes symbols into **symbol maps**, one per binary. Each
map is loaded on first use and cached by module path. When modules change (a library is loaded or
unloaded via `dlopen`/`dlclose`), Chronon diffs the old and new module
sets, evicts symbol maps for removed modules, and loads maps for newly
added ones. Maps for modules that haven't changed are kept, so a
`dlopen` in the target doesn't force re-parsing of every library.

### Finding debug info on Linux

When a binary is stripped, the symbol table alone gives you exported
function names (`malloc`, `PyObject_Call`) but not internal functions,
source files, or line numbers. To recover full symbols, Chronon searches
for separate debug info files through the mechanisms below, checked in
priority order.

`--native-symbols dynsym` reads exported function names from the module's ELF
`.dynsym` table without opening split debug files or contacting debuginfod.

#### Local `.build-id` directories

Many Linux distributions install debug info packages that place debug
files in a standard directory layout:

```
/usr/lib/debug/.build-id/ab/cdef1234...debug
```

The `ab` directory and `cdef1234...debug` filename are derived from the
binary's **Build ID**, a unique identifier (typically a SHA-1 hash) that
the linker embeds in every ELF binary. This identifier connects a
stripped production binary to its debug info, even across machines.

Chronon searches these directories automatically. The search path is
configurable through a three-level priority chain:

1. **`CHRONON_DEBUG_DIRS`** (runtime environment variable): a
   colon-separated list of directories to search. This takes highest
   priority and is useful for custom debug file locations.
2. **`CHRONON_DEFAULT_DEBUG_DIRS`** (build-time constant): baked into
   the binary at compile time. Useful for organizations that install
   debug files in a non-standard location across their fleet.
3. **`/usr/lib/debug`** (hardcoded default): the standard location used
   by most Linux distributions.

Chronon loads a matching debug file directly, including files found under a
custom debug root.

!!! info "How Build ID lookup works"
    For a binary with Build ID `00db9c4d7f584f8f...`, Chronon looks for
    `/usr/lib/debug/.build-id/00/db9c4d7f584f8f....debug` (the first
    two hex characters form the directory, the rest form the filename).
    This is the same convention used by GDB, so any debug packages
    installed for GDB work automatically with Chronon.

#### Debuginfod

When local debug files are not available, Chronon can fetch them from
remote **debuginfod** servers. Debuginfod is an HTTP-based protocol
for distributing debug info indexed by Build ID. When enabled, wholesym
queries the configured servers, downloads the matching debug file, and
caches it locally for future use.

Debuginfod is activated by setting the `DEBUGINFOD_URLS` environment
variable to a space-separated list of server URLs:

```bash
export DEBUGINFOD_URLS="https://debuginfod.ubuntu.com"
```

Downloaded debug files are cached in a local directory. The cache
location follows its own priority chain: `CHRONON_DEBUGINFOD_CACHE_DIR`
if set, then `$XDG_CACHE_HOME/chronon/debuginfod`, then
`$HOME/.cache/chronon/debuginfod`, and finally a temporary directory as
a last resort.

!!! tip "Getting better symbols"
    For the best native profiling experience:

    - **Install debug packages** for your system libraries
      (e.g. `libc6-dbg` on Debian/Ubuntu, `glibc-debuginfo` on Fedora).
    - **Set `DEBUGINFOD_URLS`** to automatically fetch debug info:
      `export DEBUGINFOD_URLS=https://debuginfod.elfutils.org/`
    - **Compile C extensions with `-g`** to include debug info in your
      own code.
    - **Use `-fno-omit-frame-pointer`** for faster, more reliable
      unwinding (especially on x86-64).

### Finding symbols on macOS

macOS symbol resolution uses the same wholesym backend but with
platform-specific adaptations.

For **user binaries and third-party libraries**, Chronon loads symbol
maps through wholesym using relative addresses (offset from the
module's load address). wholesym handles parsing Mach-O binaries,
extracting symbol tables, and looking up DWARF debug info from dSYM
bundles. Fat (universal) binaries are handled by passing
the architecture disambiguator, which selects the slice matching the
running architecture. wholesym can also use Spotlight to locate dSYM
bundles that are not co-located with the binary.

**System libraries** on modern macOS (Monterey and later) present a
special challenge. Apple ships system frameworks inside the **dyld
shared cache**, a single large file that contains all system libraries
pre-linked together. Individual `.dylib` files no longer exist on disk;
`/usr/lib/libSystem.B.dylib` is a virtual path that the dynamic linker
resolves from the cache at runtime. This means wholesym cannot simply
open the library file by path.

Chronon handles this by loading the dyld shared cache directly. It
locates the cache file (trying architecture-specific variants like
`dyld_shared_cache_arm64e` on Apple Silicon or `dyld_shared_cache_x86_64h`
on Intel), memory-maps the root file and its numbered subcache files
(`.1`, `.2`, etc.), and parses the cache structure to find the image
matching the module path. From the cache image, it builds a local
symbol table with function start addresses and names. Subcache files
and the optional `.symbols` file are loaded alongside the root cache to
ensure complete coverage.

For non-system libraries, Chronon uses wholesym directly. For system
libraries where wholesym cannot open the file (because it only exists
inside the shared cache), it falls back to the parsed cache symbol
table. This two-tier approach means that user code gets full DWARF
resolution (with source files and line numbers from dSYM bundles) while
system libraries get at least function-level symbols from the cache.

!!! note "Function starts"
    On macOS, Mach-O binaries include a `LC_FUNCTION_STARTS` load
    command containing a compressed list of function entry points
    encoded as ULEB128 deltas. Chronon parses this to establish function
    boundaries, which improves symbol table accuracy: without it, a
    symbol's size is unknown, and an address between two symbols might
    be attributed to the wrong function.

### Symbol names and mangling

Chronon reports native symbol names **as they appear in the binary**,
without demangling. C functions appear as their plain names (`malloc`,
`PyObject_Call`). C++ and Rust functions appear in their mangled form
(e.g. `_ZN4core3fmt5write17h...E` for a Rust function, or
`_ZNSt6vectorIiSaIiEE9push_backEOi` for C++ `std::vector::push_back`).
Demangling is left to the visualization tool or post-processing step,
since different output formats handle it differently.

### Python runtime filtering

When `--native` mode is active, the native stack includes frames from
libpython itself: `_PyEval_EvalFrameDefault`, `PyObject_Call`,
`cfunction_call`, and dozens of other interpreter internals. These
frames are accurate but noisy — they are the *mechanism* by which
Python executes your code, not the code itself. By default, Chronon
filters them out during [hybrid merging](hybrid-merging.md), replacing
them with the corresponding Python frames.

The symbolizer tags every module as either "Python runtime" or "not
Python runtime" by checking whether its filename matches `python` or
`libpythonX.Y`. When a symbol comes from a Python runtime module, it
is marked with `should_ignore = true`, which downstream processing uses
to suppress it from the merged output. The `--show-python-runtime` flag
disables this filtering, showing all interpreter frames alongside the
Python frames.

The symbolizer also detects **eval loop frames** by name-matching
against `_PyEval_EvalFrameDefault` and CPython 3.13+'s `_TAIL_CALL_*`
stub names. These are the anchor points where
[hybrid merging](hybrid-merging.md) splices Python frames into the
native stack.

### Native bootstrap filtering

The symbolizer caches a bootstrap tag for glibc, musl, and macOS process and
thread entry points. After inline expansion, Chronon removes only a contiguous
tagged suffix and preserves all-bootstrap stacks.

### Symbol caching

Symbol resolution is expensive: it involves parsing binary files,
reading DWARF sections, and potentially fetching from remote debuginfod
servers. But profilers see the same addresses over and over again: a
hot function that appears in thousands of samples will have the same
instruction addresses each time.

Chronon exploits this with a two-level caching strategy. At the
**address level**, resolved symbols are cached in a hash map keyed by
AVMA, with reference-counted values for cheap cloning into sample
output. The first time an address is seen, the full
resolution pipeline runs. Every subsequent sample that hits the same
address resolves instantly from the cache. At the **module level**,
wholesym symbol maps are cached by path. Loading a symbol map involves
parsing the entire binary (or fetching debug info from a debuginfod
server), so avoiding redundant loads is critical.

When modules change (libraries loaded or unloaded), Chronon clears the
address cache entirely (because addresses may have been reassigned) but
preserves symbol maps for modules that are still loaded. In practice,
after the first few hundred samples, the vast majority of symbol
lookups are cache hits and the per-sample cost of symbolization
approaches zero.

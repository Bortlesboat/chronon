# How-To Guides

These are practical recipes for common profiling tasks. Each section shows a
specific goal, the command, and what happens. Jump to whichever matches your
situation. Unlike the [Tutorial](tutorial.md), which walks through one
end-to-end workflow, these guides are independent and can be read in any order.

For the complete flag reference, see [CLI Reference](cli-reference.md).
For background on the concepts behind these recipes, see
[Concepts](concepts.md).

---

## How to inspect local variables

You are debugging a live process or core dump and want to see what
values local variables and arguments hold at the moment of capture.

```bash
chronon dump --pid 12345 --locals
chronon dump --core /tmp/core.12345 --locals
```

With `--locals`, each Python frame shows its arguments and local
variables inline, with values color-coded by type (strings in green,
numbers in yellow, None/booleans in magenta, containers in blue). User
objects expand to their attributes (instance dicts, split-key dicts,
slotted classes walked across the MRO), so a custom class shows as
`attr=value` pairs rather than an opaque `<ClassName at 0x...>`.
Dunders and internal slots are hidden by default, and the per-object
attribute count is capped with an overflow marker so a wide instance
does not drown the rest of the frame.

When you are debugging the interpreter state itself (slots, dunders,
internal refs), pass `--locals=verbose` to lift the dunder filter and
the visible-attribute cap:

```bash
chronon dump --pid 12345 --locals=verbose
```

The same traversal quotas still apply, so verbose output stays
bounded.

Values are read directly from remote memory without executing any code
in the target, so `--locals` is safe for production processes and core
dumps. Large or deeply nested objects are automatically truncated with
`...` markers, and circular references are shown as `<recursion>`.

For implementation details on how values are extracted and rendered, see
[Internals: Local Variable Inspection](../internals/locals.md).

---

## How to profile in CPU mode

You have a program that mixes computation and I/O, and you want to focus
on the compute hotspots without the I/O noise cluttering the picture.

The default (`--mode wall`) records every sample regardless of thread
state, which means `time.sleep()`, network waits, and lock contention all
appear in the profile. CPU mode filters those out:

```bash
chronon run --mode cpu -- python3 pipeline.py
chronon run --mode cpu --pid 12345 --duration 30
```

CPU mode discards samples taken while the thread is sleeping or blocked
on I/O. The resulting flamegraph shows only the code that was actively
executing on a CPU core when each sample was taken.

The practical workflow is to run both modes on the same program and
compare. If a function is prominent in the wall-clock profile but absent
from the CPU profile, it is I/O-bound: the time is spent waiting, not
computing. If a function appears in both, it is a genuine compute
hotspot and worth optimizing algorithmically. The total sample count
between wall and CPU profiles is itself informative: a large drop tells
you the program is heavily I/O-bound.

---

## How to identify GIL contention

You have a multithreaded Python program that is not scaling with thread
count. Adding more threads has not improved throughput, or it has gotten
worse. You suspect the GIL is the culprit.

GIL mode records samples only when the thread holds Python's global
interpreter lock:

```bash
chronon run --mode gil --pid 12345 --duration 60
```

Functions that dominate a GIL profile monopolize the interpreter
and prevent other Python threads from running. The key diagnostic
technique is to compare a CPU profile with a GIL profile of the same
workload. A function that is prominent in CPU mode but nearly absent in
GIL mode releases the GIL during its computation (this is typical of
NumPy, OpenSSL, and other well-written C extensions). A function that
is prominent in both CPU and GIL mode holds the interpreter lock the
entire time and blocks all other Python threads for its duration.

For a concrete example showing `matrix_multiply` (NumPy, releases
the GIL) versus `python_aggregation` (pure Python, holds the GIL), with
side-by-side flamegraphs, see
[Concepts: Profiling modes and thread state](concepts.md#profiling-modes-and-thread-state).

For the richest GIL analysis, combine GIL mode with the Gecko output
format, which adds timeline markers showing exactly when each thread
acquires and releases the lock:

```bash
chronon run --mode gil --duration 60 --format gecko -o gil.gecko.json --pid 12345
```

!!! warning "Do not read GIL mode as total CPU cost"

    GIL mode answers "who holds the interpreter lock," not "who burns
    CPU." A function can use 80% of CPU time yet hold the GIL for only
    1% of it. Always compare CPU and GIL profiles together before
    deciding where to spend optimization effort.

---

## How to find slow imports

You are profiling a startup-heavy script. Chronon shows you the slow
import directly: by default, each importlib region is collapsed into
a single `<import foo.bar>` synthetic frame naming the module being
loaded, and the underlying bootstrap tower is hidden.

```bash
chronon run -- python3 startup.py
```

A fat `<import torch>` in the resulting flamegraph immediately tells
you where startup time went, where the same workload used to show an
indistinguishable wall of `_find_and_load_unlocked` / `_gcd_import` /
`_call_with_frames_removed` stacks.

If you need the raw bootstrap tower back, for example to debug the
import machinery itself, pass `--show-importlib`:

```bash
chronon run --show-importlib -- python3 startup.py
```

If you captured a binary with `--show-importlib` and later decide you
want the noise stripped, `chronon replay --hide-importlib` filters it
out at replay time:

```bash
chronon replay profile.bin --hide-importlib -o profile.svg
```

Under the default capture, the bootstrap frames are already gone, so
`replay --hide-importlib` is a no-op in that case.

---

## How to find exception-handling hotspots

_(This mode requires **Python 3.15** in order to read the per-thread exception state.)_

You suspect that exception handling is costing more than it should.
Perhaps your code uses exceptions for control flow (like `StopIteration`
in iterators, or `KeyError` for dictionary lookups), and you want to
measure the overhead.

Exception mode records samples only when a thread has an active
exception, either during propagation (after `raise` but before being
caught) or inside an `except` block where exception information is
still present in the thread state:

```bash
chronon run --mode exception --pid 12345 --duration 30
```

Functions that never raise vanish entirely from the profile. What
remains is a focused picture of where your program spends time handling
exceptions. This is particularly useful for finding hidden costs in
try/except patterns that fire frequently, or for understanding which
exception handlers are the most expensive.

---

## How to use blocking mode for consistent stacks

You are seeing a high failed sample count in your profiles, or
`--show-stats` reports significant `Incomplete walk` errors. This
happens because Chronon's default non-blocking mode reads the target's
memory while the target is still running, and threads that change their
stack mid-read produce torn (inconsistent) frame chains that the
profiler must discard. This may occur during rapid generator switching, or in
async code.

Blocking mode suspends threads briefly for each sample, reads the stack,
then resumes:

```bash
chronon run --blocking --rate 1k -- python3 pipeline.py
```

This guarantees consistent snapshots at the cost of higher overhead.
The trade-off is straightforward: non-blocking mode is faster and has
near-zero impact on the target, but some samples will be discarded.
Blocking mode keeps every sample but briefly pauses the target on each
one.

Start with non-blocking mode (the default) and check `--show-stats`.
If `Incomplete walk` errors are below a few percent, the statistical
impact is negligible and you should stay with non-blocking. Switch to
blocking only when those errors are significant for your workload.

!!! warning

    Use moderate sampling rates with blocking mode (`--rate 1k` or
    lower). At very high rates, the target spends more time stopped than
    running, causing significant slowdown. Start at `--rate 1k` and
    increase only if you need finer resolution.

For the full technical details on torn stacks and suspension mechanics,
see [Internals: Blocking vs Non-blocking](../internals/blocking-mode.md).

---

## How to capture hybrid Python + native stacks

A flamegraph shows a Python function consuming most of the profile, but
you suspect the real work is happening inside a C extension it calls.
The default Python-only profile stops at the Python wrapper.

Enable hybrid stacks with `--native`:

```bash
chronon run --native -- python3 pipeline.py
chronon run --native --pid 12345
```

With `--native`, each sample captures both the C-level call stack (via
DWARF unwinding) and the Python frame chain, then merges them into a
single unified trace. The profiler identifies where Python's bytecode
evaluation loop appears in the native stack and replaces those frames
with the corresponding Python frames, preserving native frames from C
extensions, system libraries, and the Python runtime.

### Example

Consider a program that does NumPy linear algebra: covariance via matrix
multiply and SVD decomposition, both backed by BLAS/LAPACK C libraries:

```python
# native_demo.py
import numpy as np

def simulate_returns(n_assets=1500, n_days=2000):
    """Generate random daily returns."""
    rng = np.random.default_rng(42)
    return rng.standard_normal((n_days, n_assets)) * 0.02

def compute_risk(returns):
    """Covariance + SVD - hits BLAS dgemm and LAPACK dgesdd."""
    cov = returns.T @ returns / len(returns)
    U, s, Vt = np.linalg.svd(cov)
    return s

if __name__ == "__main__":
    returns = simulate_returns()
    for _ in range(5):
        compute_risk(returns)
```

Without `--native`, the flamegraph shows Python functions only. You can
see that `compute_risk` dominates, but the flamegraph stops at NumPy's
Python wrapper `svd`; you cannot see what the C code inside LAPACK is
doing.

```bash
chronon run -- python3 native_demo.py
```

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/native_python_only.svg"
          aria-label="Python-only flamegraph">
    <img src="../../images/native_python_only.svg" alt="Python-only flamegraph" />
  </object>
  <div class="caption">Python-only - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

With `--native`, the flamegraph breaks down into the actual BLAS and
LAPACK routines: `dgemm_nn` (matrix multiply), `dgesdd_` (SVD
decomposition), `dgebrd_` (bidiagonal reduction inside SVD), and
`dlange_` (matrix norm computation). This reveals exactly which C
functions inside the extension are expensive, the kind of insight that
is invisible without native stacks.

```bash
chronon run --native -- python3 native_demo.py
```

<div class="flamegraph-embed flamegraph-embed--scrollable">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/native_hybrid.svg"
          aria-label="Hybrid flamegraph showing Python and native frames">
    <img src="../../images/native_hybrid.svg" alt="Hybrid flamegraph showing Python and native frames" />
  </object>
  <div class="caption">Hybrid mode - hover to inspect, click to zoom, Ctrl+F to search</div>
</div>

Native unwinding adds overhead to each sample (register capture, DWARF
parsing, symbol resolution). For pure Python profiling, the default
Python-only mode is faster and produces cleaner output. Use `--native`
when you specifically need to see inside compiled extensions, not as a
blanket default.

!!! note

    At maximum sample rate, `--native` can cause ~75% slowdown on the
    profiler (not the target). Chronon warns about this and suggests
    using `--rate 100k` or lower.

---

## How to profile a non-Python binary

You want to profile a compiled executable (C, C++, Rust, Go) that is
not a Python process at all, or you want pure C-level stacks without
any Python frame merging.

```bash
chronon run --native-only -- /usr/bin/myapp arg1 arg2
chronon run --native-only --pid 12345
```

The `--native-only` flag skips Python runtime detection entirely and
profiles the target as a plain native binary. It captures C-level stack
traces using DWARF unwinding, exactly like `--native` does for the
native portion of hybrid stacks, but without looking for Python frames
at all. This works on any executable, not just Python processes.

---

## How to set up debug symbols

Native profiling produces function names like `dgemm_nn` and `dgesdd_`
only when the target binary and its libraries have debug symbols
available. Without symbols, native frames show raw hex addresses
instead, which are not useful for analysis.

### Linux: local debug files and debuginfod

Chronon resolves native symbols using multiple sources, checked in
priority order:

**1. GSYM sidecars.** In `full` mode, Chronon memory-maps a prebuilt GSYM file
when one is available. Put `app.gsym` beside `app`, or install it under a debug
root at `.build-id/ab/cdef....gsym` or `<root>/<absolute/path/to/app>.gsym`.
Chronon checks the GSYM Build ID against the loaded ELF. Create sidecars with
[`gsymtool`](https://github.com/pablogsal/gsym-rs):

```bash
gsymtool convert ./app -o ./app.gsym
```

When the file is missing, Chronon continues with DWARF. Pass `--with-gsym` (which
implies `--native-symbols full`) or set `CHRONON_WITH_GSYM=true` to build missing files in the background. A child at
niceness 19 converts one file at a time, verifies it, and publishes it to the
per-user cache. Running symbolizers check for new files between batches.

`CHRONON_GSYM_CACHE_DIR` selects the cache at runtime. Custom builds can set
`CHRONON_DEFAULT_GSYM_CACHE_DIR`. Without either override, Chronon uses
`$XDG_CACHE_HOME/chronon/gsym` (or `~/.cache/chronon/gsym`). Chronon searches
debug roots for existing sidecars separately from the managed cache. Existing
cache entries are read even when generation is disabled.

**2. Local `.build-id` directories.** If debug info packages are
installed, Chronon finds them automatically by matching the Build ID
embedded in each binary. The default search path is `/usr/lib/debug`.
You can override it with the `CHRONON_DEBUG_DIRS` environment variable
(colon-separated list of directories):

```bash
export CHRONON_DEBUG_DIRS="/opt/debug:/usr/lib/debug"
```

**3. Debuginfod servers.** If the `DEBUGINFOD_URLS` environment variable
is set, Chronon queries remote servers to fetch debug info for system
libraries that lack local debug files:

```bash
# Ubuntu / Debian
export DEBUGINFOD_URLS="https://debuginfod.ubuntu.com"

# Fedora / RHEL
export DEBUGINFOD_URLS="https://debuginfod.fedoraproject.org/"

# Arch Linux
export DEBUGINFOD_URLS="https://debuginfod.archlinux.org"
```

**4. Embedded symbols.** Chronon falls back to whatever symbols remain
in the binary itself (typically `.dynsym` for exported functions).

For your own binaries, compile with debug information (`-g` in
GCC/Clang) or keep `.debug` files alongside stripped binaries.

### macOS: dSYM bundles

On macOS, ensure dSYM bundles are available alongside your binaries.
Xcode generates these automatically for debug builds.

---

## How to profile subprocesses

Your application spawns child processes through `multiprocessing`,
`subprocess`, `concurrent.futures.ProcessPoolExecutor`, or another
mechanism. By default Chronon profiles only the root process. The
`--subprocesses` flag enables automatic discovery and profiling of the
entire process tree.

```bash
chronon run --subprocesses -- python3 parallel_etl.py
chronon run --subprocesses --pid 12345
```

When enabled, Chronon monitors the whole process tree below the target.
When a Python process appears anywhere in it, a separate Chronon instance
is automatically spawned to profile it. The processes in between do not
have to be Python: a worker started through a shell script or another
launcher is found too. Each profiler runs until its own process exits,
even if the parent that started it is already gone.

In `--perf` mode, `--subprocesses` uses perf inheritance instead of spawning
child Chronon profilers. Child process samples are written into the same output
as the root process.

### Example

A program that spawns four worker processes, each doing matrix math:

```python
# subprocess_demo.py
from multiprocessing import Process
import numpy as np

def process_chunk(chunk_id):
    """Each worker does matrix math on its chunk."""
    rng = np.random.default_rng(chunk_id)
    data = rng.standard_normal((500_000, 10))
    data = (data - data.mean(axis=0)) / data.std(axis=0)
    cov = data.T @ data / len(data)
    np.linalg.eigh(cov)

if __name__ == "__main__":
    procs = [Process(target=process_chunk, args=(i,)) for i in range(4)]
    for p in procs:
        p.start()
    for p in procs:
        p.join()
```

```bash
chronon run --subprocesses -o profile.svg -- python3 subprocess_demo.py
```

```
● Running: python3 subprocess_demo.py
● Attaching to process 97585...
● Profiling (Ctrl-C to stop)...
● Subprocess tracking enabled (python attach; --mode wall; Python children only; grace 1.5s)
● Tracking subprocess 97586 -> profile.97586.svg
● Tracking subprocess 97587 -> profile.97587.svg
● Tracking subprocess 97588 -> profile.97588.svg
● Tracking subprocess 97589 -> profile.97589.svg

● Collected 182,807 samples in 0.4s
● Writing to profile.svg...
● profile.svg written successfully!
● Shutting down 4 subprocess profiler(s)...
● Subprocess shutdown complete
● Subprocess summary: 4 discovered, 4 attached, 0 exited before attach
```

Chronon discovers each child process as it starts and spawns a profiler
for it. Each child gets its own output file with its PID in the
filename. The main process flamegraph shows time in the multiprocessing
management code, while each worker flamegraph shows time in
`process_chunk`.

With `chronon run --perf --subprocesses`, child samples are included in
the parent output instead of separate per-child files. Perf mode uses
kernel inheritance, so `--poll-interval` does not apply.

### Output file naming

The filename is derived from the parent's output path with the child's
PID inserted before the extension:

| Parent output | Child PID | Child output |
|---------------|-----------|--------------|
| `profile.svg` | 45678 | `profile.45678.svg` |
| `out.gecko.json` | 45678 | `out.45678.gecko.json` |
| (default) | 45678 | `profile.45678.svg` |

### Poll interval

The `--poll-interval` flag controls how frequently Chronon checks for
new children. It accepts unit suffixes (`100ms`, `1s`); a bare number
is treated as milliseconds:

```bash
chronon run --subprocesses --poll-interval 100ms -- python3 parallel_etl.py
```

The default is `500ms`. Lower values detect children faster but consume
more resources. Higher values reduce overhead but may miss very
short-lived processes.

When using `--native-only`, subprocess tracking profiles every process
in the tree regardless of whether it is Python. In the default mode,
only Python processes are profiled.

### Processes whose parent has exited

A launcher can start a worker and exit at once
(`sh -c 'python3 worker.py &'`), leaving the worker with no parent inside
the tree. Chronon recognises it by the process group it inherited from
the tree. Two limits follow:

- A worker that also leaves the process group (`setsid`,
  `start_new_session=True`) is missed.
- Where every command shares one process group (a script, a CI job, a
  container entrypoint), an unrelated process from that group can be
  picked up.

---

## How to label profiles and tell captures apart

Use labels to distinguish repeated captures of the same program, including
per-worker captures merged into one profile.

Every profile already records the capture host, user, pid, command line,
and timestamp automatically. Add your own labels on top with `--label`:

```bash
chronon run --label rank=0 --label job=nightly \
    -f binary -o rank0.chronon -- python train.py
```

To pull a label from the target process's environment, use `--label-from-env`.
This is useful for scheduler-provided values such as `SLURM_PROCID`. A
bare name reuses the variable name as the label; `label=VAR` renames it.
Variables that are not set on the target are skipped:

```bash
chronon run --label-from-env rank=SLURM_PROCID --label-from-env EXPERIMENT \
    -f binary -o worker.chronon -- python train.py
```

Repeating a key keeps the last value (`--label rank=0 --label rank=1` records
`rank=1`), so every output format agrees on what a label means.

Labels are stored per process, so a merge preserves the labels from every rank:

```bash
chronon replay --merge rank0.chronon rank1.chronon -f binary -o merged.chronon
```

Inspect what a profile recorded with `chronon replay`, which prints the
metadata in its header:

```bash
chronon replay rank0.chronon -f binary -o /dev/null
```

```
● Profile metadata
  ...
  Profiler: chronon 0.11.0
  Process: 40264
    Host: worker-07
    User: alice
    Command line: python train.py
    Label rank: 0
    Label job: nightly
```

The metadata round-trips through replay and merge, and the Python API
exposes it via `Profile.host`, `.user`, `.command_line`, `.labels`, and
`.processes`. See
[CLI Reference: Capture metadata](cli-reference.md#capture-metadata).

---

## How to link Pyroscope profiles to OpenTelemetry spans

`--otel-context` adds `trace_id` and `span_id` labels to Pyroscope samples.
Grafana can use these labels to show a profile for a span in Tempo.
The feature requires Linux x86-64 with glibc and a supported Python runtime.

### Prepare the application

Configure your OpenTelemetry SDK to export traces to Tempo.
Use an instrumentation bridge that publishes the shared process and thread
context described below. An OpenTelemetry SDK alone does not supply this context.

Chronon reads an `OTEL_CTX` process mapping and the `otel_thread_ctx_v1` TLS
variable. It accepts process context version 2 with the `tlsdesc_v1_dev` or
`tls_v1` thread schema. The publisher must update each thread's record when its
active span changes. Chronon does not install this publisher or export traces.

Set the `pyroscope.profile.id` attribute on each span that needs a profile link.
Use the span ID as 16 lowercase hexadecimal digits. For example, an SDK span
processor can set this attribute when the span starts:

```python
from opentelemetry.sdk.trace import SpanProcessor


class ProfileIdProcessor(SpanProcessor):
    def on_start(self, span, parent_context=None):
        span.set_attribute("pyroscope.profile.id", f"{span.context.span_id:016x}")


# Add this processor to your application's TracerProvider before it creates spans.
provider.add_span_processor(ProfileIdProcessor())
```

This processor adds the Grafana attribute. Your instrumentation bridge must
also publish the shared context for Chronon to read.

### Capture the profiles

Set the Pyroscope service name to the trace resource's `service.name` value:

```bash
chronon run --otel-context -f pyroscope \
  --pyroscope-base-url http://127.0.0.1:4040 \
  --pyroscope-service-name checkout \
  -- python3 app.py
```

For an active process, replace `-- python3 app.py` with `--pid 12345`.
To save a local profile too, add `-f pprof -o profile.pb.gz`.
Only the Pyroscope stream receives the span labels.

### Connect Tempo to Pyroscope in Grafana

Add Tempo and Pyroscope as data sources in Grafana.
In the Tempo data source, configure **Trace to profiles** with these values:

| Setting | Value |
|---------|-------|
| Data source | Your Pyroscope data source |
| Tag | Map `service.name` to `service_name` |
| Profile type for `--mode wall` or `--mode all` | `wall:wall:nanoseconds:wall:nanoseconds` |
| Profile type for `--mode cpu` | `process_cpu:cpu:nanoseconds:cpu:nanoseconds` |
| Profile type for `--mode gil` | `gil:gil:nanoseconds:gil:nanoseconds` |

For provisioned data sources, add this configuration to the Tempo data source.
Replace `pyroscope` with your Pyroscope data source UID:

```yaml
jsonData:
  tracesToProfiles:
    datasourceUid: pyroscope
    profileTypeId: "wall:wall:nanoseconds:wall:nanoseconds"
    tags:
      - key: service.name
        value: service_name
```

Open a trace in Grafana Explore. Expand a span with the `pyroscope.profile.id`
attribute. Select **Profiles for this span** to view its profile.
Grafana also shows an embedded flame graph when profile data is available.
See [Grafana's trace-to-profiles guide](https://grafana.com/docs/grafana/latest/datasources/tempo/configure-tempo-data-source/configure-trace-to-profiles/)
for more configuration options.

### Capture behavior and missing profiles

`--otel-context` does not enable `--blocking`. Default Python capture keeps
threads active. A span can change between the context read and the stack read,
so nonblocking capture does not guarantee an exact association at span boundaries.
Use `--blocking` when you need to stop the target thread during capture.

Chronon retries discovery once per second until it finds the shared context.
Early samples can have no span labels if the application initializes its
publisher after capture starts. Missing or invalid context does not stop capture.
Samples outside an active span also have no span labels.

If a profile link is missing, check the span's `pyroscope.profile.id` attribute
and the Tempo data source configuration. If the linked profile is empty, check
the shared context publisher, service name, profile type, and time range.
A short span can finish between samples and have no profile.

The option cannot be combined with `--perf` or `--native-only`.
Musl-based processes do not produce span labels through this reader.

---

## How to analyze a core dump

A Python process crashed and the operating system wrote a core dump. You
want to extract the Python stack traces to understand what the process
was doing at the moment of the crash. This is post-mortem debugging: the
process is gone, but its memory image survives.

This feature is available on **Linux only**.

=== "Quick core triage"

    ```bash
    chronon dump --core /path/to/core
    ```

=== "Hybrid Python + native crash analysis"

    ```bash
    chronon dump --core /path/to/core --native --lib-method auto
    ```

Chronon reads the core file, locates the Python runtime structures in
the saved memory image, and walks the frame chains exactly as it would
for a live process. The output shows full stack traces for every thread,
with function names, filenames, and line numbers. The same code path is
used for core dumps and live processes.

Adding `--native` produces hybrid Python + C traces, showing the
complete call chain from `main()` through C extensions into Python. This
is particularly useful for crashes in C extensions, where the Python
backtrace alone may not show the actual crash site.

### Enabling core dumps on your system

Most systems disable core dumps by default or limit their size. To
enable them:

```bash
# Remove the core file size limit
ulimit -c unlimited

# Configure where core dumps are written
echo "/tmp/core.%p" | sudo tee /proc/sys/kernel/core_pattern
```

This writes core dumps to `/tmp/core.<PID>`.

### Capturing a core from a running process

You do not have to wait for a crash. `gcore` captures the memory of a
running process without killing it:

```bash
gcore -o /tmp/core 12345
```

This creates `/tmp/core.12345` while leaving process 12345 running.
This is useful for capturing the state of a misbehaving but still alive
process.

### Library discovery for symbol resolution

To resolve symbols in core dumps, Chronon must find the shared libraries
that were loaded when the process crashed. The `--lib-method` flag
controls which discovery method is used:

```bash
chronon dump --core /path/to/core --lib-method auto        # default: try both
chronon dump --core /path/to/core --lib-method rendezvous
chronon dump --core /path/to/core --lib-method nt-file
```

**Rendezvous** uses the dynamic linker's `r_debug` structure to find
loaded libraries and works in most cases. **NT_FILE** reads the
`NT_FILE` note from the core file, which lists memory-mapped files; it
is a fallback when rendezvous fails. **Auto** tries both.

!!! tip "Method fallback strategy"

    Use `auto` first. If native symbolization is incomplete, retry with
    explicit `rendezvous`, then `nt-file`, and keep the run that
    resolves the most frames.

### Practical considerations

Keep the original binaries. Core dump analysis works best when the exact
binaries and shared libraries from the crash are available on the
analysis machine. If the core was generated on a different machine, copy
the Python binary and relevant `.so` files alongside it.

Debug symbols matter for native frames. Without symbols, native frames
show raw addresses. Python frames are always resolved from the
interpreter's own metadata, so they work even without debug symbols.

Core dumps can be large. A Python process with significant data in
memory can produce multi-gigabyte core files. Use `gcore` for targeted
capture rather than enabling system-wide core dumps.

You can combine core dump analysis with live profiling. If a process
crashes intermittently, use Chronon's live profiling (`run`) to
understand its normal behavior, then `dump --core` to understand the
crash. Same tool, same output format, same mental model.

---

## How to output to Firefox Profiler

You need richer analysis than a static flamegraph provides: a timeline
showing how behavior changes over the profiling session, per-thread
views, GIL/CPU state markers, or an interactive call tree.

```bash
chronon run --format gecko -o profile.gecko.json -- python3 pipeline.py
```

```
● Collected 522,810 samples in 2.0s
● Writing to profile.gecko.json...
Gecko profile written to profile.gecko.json
Open in Firefox Profiler: https://profiler.firefox.com/
```

To view the output, open
[profiler.firefox.com](https://profiler.firefox.com/) in your browser and
load the JSON file. The profiler runs entirely client-side; your data
never leaves your machine.

The Firefox Profiler provides a timeline with colored markers showing
GIL state transitions, CPU activity, and garbage collection. You can
select a time range to analyze just that portion. It also offers a call
tree view, a flamegraph view, and a marker chart showing interval
markers for GIL held/released, CPU on/off, and GC activity.

!!! tip

    Use `--gecko-skip-idle` to exclude idle threads from the output.
    This produces smaller files and cleaner visualizations for processes
    with many idle threads (web servers, thread pools).

!!! note

    When using Gecko format, Chronon automatically captures full thread
    state metadata (GIL, CPU, GC) regardless of the `--mode` setting,
    because the Firefox Profiler benefits from the complete picture.

---

## How to output to Speedscope

You want the Sandwich view (callers and callees of a specific function),
or you prefer Speedscope's interface and its Time Order view for
understanding execution patterns that flamegraphs collapse.

```bash
chronon run --format speedscope -o profile.speedscope.json -- python3 pipeline.py
```

Open the result at [Speedscope](https://www.speedscope.app/) or
install Speedscope locally. Like the Firefox Profiler, it runs
client-side.

Speedscope offers three views. **Time Order** shows function calls in
chronological order, useful for spotting patterns and phases. **Left
Heavy** groups identical stacks together like a flamegraph, good for
finding hotspots. **Sandwich** lets you select a function and see both
its callers and callees, useful for understanding how a function is used
across different call sites.

---

## How to capture binary profiles for later analysis

You are profiling in production and want to minimize overhead, or you
want to collect a single profile and then generate multiple output
formats from it without re-profiling.

```bash
chronon run --format binary -o profile.bin -- python3 pipeline.py
```

Binary files cannot be viewed directly. Their purpose is efficient
capture: the sampling loop runs faster because no visualization data
structures are built during profiling. Binary format uses delta
compression for timestamps and string/frame tables, and zstd compression
is applied by default.

This makes binary format ideal for production environments where you
want to minimize profiler overhead, for archiving profiles for later
analysis, and for workflows where you want to generate both a flamegraph
and a Gecko profile from the same capture. To disable compression, pass
`--binary-compression false`.

To turn a captured binary profile into any other format later, use
`chronon replay`:

```bash
# Render the same capture into multiple visualizations
chronon replay profile.bin -o profile.svg
chronon replay profile.bin --format gecko       -o profile.gecko.json
chronon replay profile.bin --format speedscope  -o profile.speedscope.json
chronon replay profile.bin --format stackcollapse -o profile.folded
```

Replay progress is written to **stderr**, so you can pipe stdout into a
file or another tool without corrupting the output. Pass
`--full-filenames` to keep full paths instead of basenames in the
rendered output, which helps when several modules share the same file
name across packages.

---

## How to set up platform permissions

Chronon reads the target process's memory to capture stack traces. This
requires elevated permissions on most operating systems. Attach
permissions are the single most common setup issue; if Chronon cannot
attach, the OS is almost certainly blocking it.

### Linux

Chronon uses `process_vm_readv` and `ptrace` to read the target
process's memory. The default Yama ptrace scope of 1 restricts tracing
to parent processes only, which means Chronon cannot attach to arbitrary
processes by default.

Perf mode (`chronon run --perf`) uses Linux perf events instead of
ptrace sampling. It usually needs `kernel.perf_event_paranoid=-1`, root,
or CAP_PERFMON, and can also be limited by the perf ring-buffer
memory-lock budget (`kernel.perf_event_mlock_kb`) or an oversized
`--native-stack-size`. If only kernel stacks are denied, pass
`--kernel false` to collect user-space stacks.

The quickest fix is to relax the ptrace scope for the current boot:

```bash
echo 0 | sudo tee /proc/sys/kernel/yama/ptrace_scope
```

This allows any process to trace any other process owned by the same
user. On shared systems where this is too permissive, grant
`CAP_SYS_PTRACE` to the Chronon binary instead:

```bash
sudo setcap cap_sys_ptrace=ep $(which chronon)
```

You can also run Chronon as root, which bypasses all ptrace restrictions.

### macOS

Chronon uses `task_for_pid()` to access the target process. This
requires running as root, having the
`com.apple.security.cs.debugger` entitlement on the binary, or adjusting
System Integrity Protection (not recommended).

The simplest approach is to run with `sudo`:

```bash
sudo chronon run --pid 12345
```

On macOS, stop native profiling with Ctrl-C or SIGTERM. If Chronon is
SIGKILLed while a target thread is suspended, Mach does not release that
thread's suspend count when Chronon exits, and the thread can remain stopped.

---

## How to use the control channel for runtime commands

You know you will have a long-running profiling session and you want to interact
with it without stopping collection: take point-in-time snapshots, pause/resume
sampling, or stop gracefully from another terminal.

The `--control` flag prepares a channel that accepts commands from external
processes while profiling continues uninterrupted.

### Fire-and-forget with FIFOs

A named pipe (FIFO) is the simplest option. Write a command; Chronon
reads and executes it. No response is sent back.

```bash
chronon run --control fifo:/tmp/chronon-ctl -- python3 app.py
```

From another terminal:

```bash
# Take a snapshot (writes current data to a sequenced file)
echo snapshot > /tmp/chronon-ctl

# Pause collection (profiling continues, samples discarded)
echo disable > /tmp/chronon-ctl

# Resume collection
echo enable > /tmp/chronon-ctl

# Stop profiling gracefully
echo stop > /tmp/chronon-ctl
```

FIFOs are ideal for scripted workflows where you do not need
confirmation that the command succeeded.

### Request/response with Unix sockets

A Unix domain socket provides structured replies so the sender knows
whether a command succeeded and can read the result:

```bash
chronon run --control unix:/tmp/chronon.sock -- python3 app.py
```

From another terminal:

```bash
printf 'snapshot\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
# => ok snapshot /tmp/profile.001.svg

printf 'snapshot\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
# => ok snapshot /tmp/profile.002.svg

printf 'stop\n' | socat - UNIX-CONNECT:/tmp/chronon.sock
# => ok stop
```

Responses follow a simple format: `ok <command> [detail]` on success,
`err <command> <message>` on failure.

### Control channel permissions

To set explicit permissions on the FIFO or socket, add `--control-mode`:

```bash
chronon run --control unix:/tmp/chronon.sock --control-mode 0777 -- python3 app.py
```

The mode is octal (`777` and `0777` are equivalent), from `0000` to `0777`,
and overrides the process umask.

### Supported commands

| Command | Description |
|---------|-------------|
| `snapshot` | Flush current data to disk with a sequenced filename, continue profiling |
| `stop` | Stop profiling gracefully |
| `enable` | Resume sample collection (after a previous `disable`) |
| `disable` | Pause sample collection; samples are discarded until `enable` |

When `--subprocesses` is enabled, send commands to the root control channel.
Snapshots, pause, and resume apply to all attached worker profilers. A worker
attached during a pause starts paused. With `--merge`, a snapshot combines
the workers' data into one output file; otherwise each worker writes its own
snapshot. Replies report how many workers acknowledged the command and
identify incomplete broadcasts. `stop` shuts down the whole profiling session.

### Snapshot file naming

Snapshot files are named sequentially based on the output path:

| Output path | Snapshot 1 | Snapshot 2 |
|-------------|------------|------------|
| `profile.svg` | `profile.001.svg` | `profile.002.svg` |
| `out.gecko.json` | `out.001.gecko.json` | `out.002.gecko.json` |

Each snapshot captures all data collected up to that point. Profiling
continues after the snapshot, so subsequent snapshots contain
progressively more data.

!!! tip

    Combine `--control` with `--duration 0` (the default) for
    indefinite profiling that you stop explicitly via the control
    channel. This is useful for production monitoring where you want to
    capture snapshots on demand rather than on a fixed schedule.

---

## How to troubleshoot profiling failures

Something went wrong: zero samples, permission errors, empty
flamegraphs, or unexpectedly high failure rates. Start by enabling
verbose logging, which prints detailed diagnostic information about
every step of the profiling process:

```bash
RUST_LOG=debug chronon run --pid 12345
```

**"Permission denied"** means the OS is blocking access. For normal
sampling this usually means ptrace restrictions; for `--perf` it usually
means Linux perf permissions such as `kernel.perf_event_paranoid`,
CAP_PERFMON, or the perf memory-lock budget. See
[How to set up platform permissions](#how-to-set-up-platform-permissions)
above for the one-time fix.

**"Chronon couldn't start `<program>`"** means the target command could
not be executed. Fix the command path, executable bit, or environment;
this is not a Linux perf or ptrace permission failure.

**"Could not find Python runtime"** means the target is not upstream CPython
3.13+, is an unpatched CPython 3.12 process, or the runtime has not initialized
yet. If you are
profiling a script via `run --`, Chronon waits for initialization
automatically. If you are attaching by PID, the target may be running
an older Python version that Chronon does not support.

**No samples / no output** means Chronon produced no replayable output
samples. It removes stale output at that path rather than leaving an old
profile behind. Try a longer duration, a lower rate, or profile while
the target is active. In `--perf`, this can mean the target was idle,
sleeping, or blocked for the whole run because perf samples CPU time
only. It can also mean perf events were recorded but stacks were filtered
or truncated; retry with `--show-stats`, check Python perf support for
attach targets, or lower `--native-stack-size`.

**High failed sample count** is normal for programs with deep recursion,
rapid generator/coroutine switching, or heavy asyncio code. The profiler
reads stacks while the target runs and discards inconsistent reads. Use
`--show-stats` to see a detailed error breakdown. If `Incomplete walk`
errors are significant for your workload, switch to blocking mode (see
[How to use blocking mode](#how-to-use-blocking-mode-for-consistent-stacks))
which eliminates torn stacks at the cost of slightly higher overhead.

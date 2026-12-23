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

You want to inspect local variables and arguments in a live process or core dump.

```bash
chronon dump --pid 12345 --locals
chronon dump --core /tmp/core.12345 --locals
```

With `--locals`, each Python frame shows arguments and local variables with colors for their types.
Strings are green, numbers are yellow, None and booleans are magenta, and containers are blue.
User objects expand to attributes such as `attr=value`.
This includes instance dictionaries, split-key dictionaries, and slotted classes across the MRO.

Chronon hides dunders and internal slots by default.
It limits the number of visible attributes per object.
An overflow marker identifies objects with more attributes.

To inspect interpreter details such as slots, dunders, or internal references, use `--locals=verbose`.
This removes the dunder filter and the limit on visible attributes:

```bash
chronon dump --pid 12345 --locals=verbose
```

The same traversal quotas still apply, so verbose output stays
bounded.

Chronon reads values from remote memory without code execution in the target.
Use this with live production processes or core dumps.
It truncates large or deeply nested objects with `...` markers.
Circular references appear as `<recursion>`.

For implementation details on how values are extracted and rendered, see
[Internals: Local Variable Inspection](../internals/locals.md).

---

## How to profile in CPU mode

Your program mixes computation and I/O.
Use CPU mode to focus on CPU-active stacks.

The default (`--mode wall`) records every sample regardless of thread
state, which means `time.sleep()`, network waits, and lock contention all
appear in the profile. CPU mode filters those out:

```bash
chronon run --mode cpu -- python3 pipeline.py
chronon run --mode cpu --pid 12345 --duration 30
```

CPU mode excludes samples from threads that sleep or block on I/O.
The flamegraph shows stacks with OS state that indicates CPU activity.
On Linux, this also includes runnable threads that wait on a run queue.

Capture both wall and CPU profiles of the same workload.
A function present only in wall mode can account for I/O or lock waits.
A function present in both can account for CPU work.
Compare the stacks before you select an optimization.

---

## How to identify GIL contention

Your multithreaded program does not scale with thread count.
More threads do not improve throughput, or they reduce it.
You suspect GIL contention.

GIL mode records samples only when the thread holds Python's global
interpreter lock:

```bash
chronon run --mode gil --pid 12345 --duration 60
```

Functions that dominate a GIL profile account for many samples with the lock held.
Compare CPU and GIL profiles of the same workload.
A function with many CPU samples but few GIL samples can release the lock during computation.
NumPy and OpenSSL often do this in C extensions.
A function that appears in both profiles does CPU work with the lock held.

For an example with `matrix_multiply` (NumPy, releases
the GIL) versus `python_aggregation` (pure Python, holds the GIL), with
side-by-side flamegraphs, see
[Concepts: Profiling modes and thread state](concepts.md#profiling-modes-and-thread-state).

Use Gecko output to inspect GIL state on a timeline.
The markers show sampled lock state for each thread:

```bash
chronon run --duration 60 --format gecko -o gil.gecko.json --pid 12345
```

Omit `--mode gil` for this view. Chronon records both the intervals when a
thread holds the GIL and the intervals when it does not.

!!! warning "Do not read GIL mode as total CPU cost"

    GIL mode answers "who holds the interpreter lock," not "who burns
    CPU." A function can use 80% of CPU time yet hold the GIL for only
    1% of it. Always compare CPU and GIL profiles together before you select an optimization.

---

## How to find slow imports

You want to find slow imports during startup.
Chronon combines each importlib region into a synthetic frame such as `<import foo.bar>`.
The frame names the module and hides the importlib bootstrap frames.

```bash
chronon run -- python3 startup.py
```

A wide `<import torch>` frame shows that the import accounts for many samples.
Without this grouping, the same work appears across importlib functions such as `_find_and_load_unlocked`, `_gcd_import`, and `_call_with_frames_removed`.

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

You suspect that exception handling adds overhead.
Your code can use exceptions for control flow, such as `StopIteration` in iterators or `KeyError` for dictionary lookups.
Use exception mode to inspect that work.

Exception mode records samples only when a thread has an active exception.
This includes exception propagation and execution inside an `except` block with exception information in the thread state:

```bash
chronon run --mode exception --pid 12345 --duration 30
```

Exception mode focuses the profile on exception activity.
Use it to inspect frequently used exception handlers or exceptions for control flow.

---

## How to use blocking mode for consistent stacks

Your profile has many failed samples, or `--show-stats` reports many `Incomplete walk` errors.
Default nonblocking capture reads memory while target threads execute.
A thread can change its stack between reads and produce an inconsistent frame chain.
Chronon discards that sample.
Rapid generator switches and async code can increase this failure rate.

Blocking mode suspends threads briefly for each sample, reads the stack,
then resumes:

```bash
chronon run --blocking --rate 1k -- python3 pipeline.py
```

Blocking mode prevents target stack changes during capture.
It adds a short pause to each sample and increases overhead.
Default nonblocking mode avoids that pause, but inconsistent reads can cause failed samples.
Blocking mode can also fail for reasons unrelated to stack changes.

Start with nonblocking mode (the default).
Inspect `--show-stats`.
If `Incomplete walk` errors are below a few percent, keep nonblocking mode.
Use blocking mode when those errors affect your analysis.

!!! warning

    Use moderate sampling rates with blocking mode (`--rate 1k` or
    lower). High rates can make target suspension a large part of elapsed time. Start at `--rate 1k` and
    increase only if you need finer resolution.

For the full technical details on torn stacks and suspension mechanics,
see [Internals: Blocking vs Non-blocking](../internals/blocking-mode.md).

---

## How to capture hybrid Python + native stacks

A Python function accounts for most samples, but you suspect a C extension does the work.
The default Python profile shows the caller without the native frames.

Enable hybrid stacks with `--native`:

```bash
chronon run --native -- python3 pipeline.py
chronon run --native --pid 12345
```

With `--native`, each sample combines a native stack and a Python frame chain.
Chronon finds the bytecode evaluation loop in the native stack.
It replaces those runtime frames with the associated Python frames.
The result retains native frames from extensions, system libraries, and the Python runtime.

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
Python wrapper `svd`. The profile does not show the C functions inside LAPACK.

```bash
chronon run -- python3 native_demo.py
```

<div class="flamegraph-embed">
  <object class="flamegraph-svg" type="image/svg+xml" data="../../images/native_python_only.svg"
          aria-label="Python-only flamegraph">
    <img src="../images/native_python_only.svg" alt="Python-only flamegraph" />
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
    <img src="../images/native_hybrid.svg" alt="Hybrid flamegraph showing Python and native frames" />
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
    profiler (not the target). Chronon warns about this and suggests `--rate 100k` or lower.

---

## How to profile JIT-compiled code

Your Python application calls generated machine code, such as a Numba function.
A Python-only profile attributes that work to the Python caller.
On 64-bit Linux, native capture can resolve generated functions when the
runtime publishes GDB JIT registrations and unwind information.

### Numba example

Install Numba into a supported Python environment:

```bash
python3 -m pip install numba
```

Save this program as `jit_demo.py`:

```python
--8<-- "docs/guide/examples/jit_demo.py"
```

Enable Numba debug information before compilation.
Capture hybrid stacks:

```bash
NUMBA_DEBUGINFO=1 chronon run --native -o jit.svg -- python3 jit_demo.py
```

Open `jit.svg` and search for `accumulate`.
The native frames can show the generated function as a callee of its Python caller.
The initial compilation also appears in the profile.

### LLVM JITs

Chronon can also inspect LLVM JIT code on 64-bit Linux when the runtime
publishes GDB JIT registrations with generated ELF objects.
LLVM's [MCJIT debugger support](https://llvm.org/docs/DebuggingJITedCode.html)
implements this interface.
ORC applications can publish registrations through facilities such as
[`ELFDebugObjectPlugin`](https://llvm.org/docs/doxygen/classllvm_1_1orc_1_1ELFDebugObjectPlugin.html).
The runtime must enable this support before capture.

The executable or a mapped library must expose `__jit_debug_descriptor` for registry discovery.
The registered objects must describe the runtime code addresses.
Readable, relocated `.eh_frame` data lets Chronon unwind through the generated code.

For a standalone LLVM JIT application, use native-only capture:

```bash
chronon run --native-only -o llvm-jit.svg -- ./my-jit-program
```

Replace `./my-jit-program` with your executable.
For an LLVM JIT inside a Python application, use `--native` to retain Python callers.
Open the profile and search for a generated function name.

LLVM use alone does not guarantee that a runtime publishes the required registrations.
Configure its GDB JIT support before launch.
`NUMBA_DEBUGINFO=1` applies to Numba, not to every LLVM JIT.
The source-location limits below also apply to LLVM JIT code.

### Perf capture and attachment

For Numba perf capture on Linux, enable `NUMBA_DEBUGINFO=1`:

```bash
NUMBA_DEBUGINFO=1 chronon run --perf --format binary -o jit.bin -- python3 jit_demo.py
chronon replay jit.bin -o jit-perf.svg
```

For attachment to a Numba application, start the target with `NUMBA_DEBUGINFO=1`.
An environment variable on Chronon cannot change code that the target already compiled.
For perf attachment, Python frames resolve only if the target already runs
with `-X perf` or `PYTHONPERFSUPPORT=1`.
Without Python perf support, Chronon gives a warning and records the other frames.
See [CLI Reference: Perf mode](cli-reference.md#stack-options).

### Limits and incomplete stacks

Generated names do not imply generated source locations. Chronon does not
read JIT source locations. A runtime without GDB JIT registrations can still
produce unresolved addresses or incomplete stacks.

Chronon checks for registrations at most once every 100 ms, except after mapping changes.
It can miss registrations that exist for less than that interval.
Perf copies at most 65,528 bytes of user stack per event.
For larger generated frames, compare native capture with a larger stack copy:

```bash
NUMBA_DEBUGINFO=1 chronon run --native --native-stack-size 1048576 \
  -o jit-large-stack.svg -- python3 jit_demo.py
```

Core-file dumps also support JIT frames with `--native` or `--native-only`.
The core must contain the registrations, generated ELF images, and unwind data.
The original executable and shared libraries must remain available.
See [Linux JIT code](../internals/native-unwinding.md#linux-jit-code) for the full limits.

---

## How to profile a non-Python binary

You want to profile a compiled executable such as a C, C++, Rust, or Go program.
Use native-only capture to inspect its stacks without Python frame integration.

```bash
chronon run --native-only -- /usr/bin/myapp arg1 arg2
chronon run --native-only --pid 12345
```

`--native-only` skips Python runtime detection and captures native stacks with DWARF unwind information.
It uses the same native stack capture as `--native`, but does not search for Python frames.
Use it with any native executable.

---

## How to set up debug symbols

Native profiling produces function names like `dgemm_nn` and `dgesdd_`
only when the target binary and its libraries have debug symbols
available. Without symbols, native frames show raw hex addresses
instead, which are not useful for analysis.

### Linux: local debug files and debuginfod

Chronon resolves native symbols from multiple sources, checked in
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
per-user cache. Active symbolizers check for new files between batches.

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

## How to profile subinterpreters

Your application creates Python interpreters inside one process.
By default, `chronon run` captures only the main interpreter, ID 0.
Use `--subinterpreters` to include the other interpreters.
This option differs from `--subprocesses`, which follows separate processes.

This example requires CPython 3.14 or newer for
[`concurrent.interpreters`](https://docs.python.org/3.14/library/concurrent.interpreters.html).
Save the program as `subinterpreter_demo.py`:

```python
--8<-- "docs/guide/examples/subinterpreter_demo.py"
```

Capture the same workload with and without interpreter selection:

```bash
chronon run -o main-interpreter.svg -- python3.14 subinterpreter_demo.py
chronon run --subinterpreters -f binary -o interpreters.bin -- python3.14 subinterpreter_demo.py
chronon replay interpreters.bin -o all-interpreters.svg
```

The default profile excludes Python work inside `calculate` in the subinterpreter.
The second profile includes that work.
Search for `calculate` and `<interpreter` in `all-interpreters.svg`.

When one interpreter calls another on the same OS thread, Chronon combines their frames into one stack.
The combined stack counts as one sample.
Frames such as `<interpreter 1>` mark the interpreter segments in that stack.
Interpreter IDs depend on the target process.
Threads that sleep remain visible in wall mode even after they release the GIL.

`--subinterpreters` cannot accompany `--native-only` or `--perf`.
With `--native --native-all-threads`, excluded interpreter threads can still
appear as native stacks. `--subinterpreters` controls their Python frames.
The Python API also accepts `subinterpreters=True`.
See [Python API: Subinterpreters](../python-api/how-to.md#how-to-profile-subinterpreters).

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

On Linux, `--subprocesses` with `--blocking`, `--native`, `--native-only`, or
`--syscalls` needs more privileges than a run without `--subprocesses`. See
[Platform permissions](#how-to-set-up-platform-permissions).

In `--perf` mode, `--subprocesses` uses perf inheritance without separate child Chronon profilers. Child process samples are written into the same output
as the root process.

### Example

A program that spawns four worker processes, each with matrix computations:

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

● Collected 200 sample records in 2.0s
● Writing to profile.svg...
● Wrote profile to profile.svg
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
new children. It accepts unit suffixes (`100ms`, `1s`). A bare number
is treated as milliseconds:

```bash
chronon run --subprocesses --poll-interval 100ms -- python3 parallel_etl.py
```

The default is `500ms`. Lower values detect children faster but consume
more resources. Higher values reduce overhead but can miss very
short-lived processes.

With `--native-only`, subprocess capture profiles every process
in the tree regardless of whether it is Python. In the default mode,
only Python processes are profiled.

### Processes whose parent has exited

A launcher can start a worker and exit at once
(`sh -c 'python3 worker.py &'`), so the worker no longer has a parent inside the tree. Chronon recognizes it by the process group it inherited from
the tree. Two limits follow:

- A worker that also leaves the process group (`setsid`,
  `start_new_session=True`) is missed.
- Where every command shares one process group (a script, a CI job, a
  container entrypoint), Chronon can also include unrelated processes from that group.

---

## How to identify threads by name

Your profile has many worker threads, and numeric thread IDs are difficult to compare.
On Linux, Chronon reads OS thread names from `/proc/<pid>/task/<tid>/comm`.
Firefox Profiler, Speedscope, and Perfetto display these names.
Binary capture retains the names through replay and merge.

For a small example, save this program as `named_threads.py`:

```python
import threading
import time

worker = threading.Thread(name="io-worker", target=time.sleep, args=(5,))
worker.start()
worker.join()
```

Use CPython 3.14 or newer, which sets the OS name when a thread starts:

```bash
chronon run -f binary -o threads.bin -- python3.14 named_threads.py
chronon replay threads.bin -f gecko -o threads.gecko.json
```

Open `threads.gecko.json` in Firefox Profiler and find `io-worker`.
Use wall mode for this example because the worker sleeps.
CPU mode and perf capture exclude idle time.

Chronon reads OS names independently of Python's `Thread.name` attribute.
Older Python versions do not automatically copy that attribute to the OS.
Linux limits OS thread names to 15 bytes.
Chronon refreshes names at most once per second, so it can miss brief name changes.
If a name is unavailable, the profile retains the thread ID.
See [Python thread names](https://docs.python.org/3.14/library/threading.html#threading.Thread.start)
for the Python behavior.

---

## How to label profiles and tell captures apart

Use labels to distinguish repeated captures of the same program, such as
per-worker captures merged into one profile.

Binary profiles retain the capture host, user, PID, command line, and timestamp.
Other output formats retain different subsets of this metadata.
Add your own capture labels with `--label`:

```bash
chronon run --label rank=0 --label job=nightly \
    -f binary -o rank0.chronon -- python train.py
```

To pull a label from the target process's environment, use `--label-from-env`.
This is useful for scheduler-provided values such as `SLURM_PROCID`. A
bare name reuses the variable name as the label. `label=VAR` renames it.
Variables that are not set on the target are skipped:

```bash
chronon run --label-from-env rank=SLURM_PROCID --label-from-env EXPERIMENT \
    -f binary -o worker.chronon -- python train.py
```

A repeated key keeps the last value.
For example, `--label rank=0 --label rank=1` records `rank=1`
in formats that retain capture labels.

Labels are stored per process, so a merge preserves the labels from every rank:

```bash
chronon replay --merge rank0.chronon rank1.chronon -f binary -o merged.chronon
```

Inspect what a profile recorded with `chronon replay`, which prints the
metadata in its header:

```bash
chronon replay rank0.chronon -f binary -o rank0-inspected.chronon
```

```
● Profile metadata
  ...
  Profiler: chronon 0.17.1
  Process: 40264
    Host: worker-07
    User: alice
    Command line: python train.py
    Label rank: 0
    Label job: nightly
```

This command also writes a binary copy to `rank0-inspected.chronon`.
Use a regular file as the replay destination.

The metadata round-trips through replay and merge, and the Python API
exposes it via `Profile.host`, `.user`, `.command_line`, `.labels`, and
`.processes`. See
[CLI Reference: Capture metadata](cli-reference.md#capture-metadata).

---

## How to send profiles to Pyroscope

You want profiles from several processes in one server, with labels for each service or job.
Chronon uploads pprof windows during capture. The application does not need
OpenTelemetry instrumentation for this workflow.

### Start a local server

For a local Docker session, start Pyroscope in a separate terminal:

```bash
docker run --rm --name chronon-pyroscope -p 127.0.0.1:4040:4040 grafana/pyroscope:latest
```

Wait for the server's readiness endpoint to return HTTP 200:

```bash
curl --fail --retry 120 --retry-connrefused --retry-delay 1 http://127.0.0.1:4040/ready
```

The server can return HTTP 503 during startup.
This example uses a temporary container without persistent storage.
For server deployment and Grafana configuration, see
[Get started with Pyroscope](https://grafana.com/docs/pyroscope/latest/get-started/).

### Capture and view a profile

The commands below use `pipeline.py` as the application entry point.
Replace it with your own script.

Send CPU samples to the server with an explicit service name:

```bash
chronon run --mode cpu -d 30s -f pyroscope \
  --pyroscope-base-url http://127.0.0.1:4040 \
  --pyroscope-service-name data-pipeline \
  --pyroscope-label environment=local \
  -- python3 pipeline.py
```

Open the server at `http://127.0.0.1:4040`, or select its Pyroscope data source in Grafana.
Select `service_name=data-pipeline`, the `process_cpu` series, and the capture time range.
This series contains `cpu` sample values in nanoseconds.
Wall-mode captures instead use the `wall` series.
The default upload interval is 10 seconds. Chronon flushes the final window at shutdown.

To retain a local capture too, repeat `--format`:

```bash
chronon run --mode cpu -d 30s -f binary -f pyroscope -o pipeline.bin \
  --pyroscope-service-name data-pipeline -- python3 pipeline.py
chronon replay pipeline.bin -o pipeline.svg
```

Chronon sends the same samples to both outputs.
You can select one local format alongside Pyroscope.
With only `-f pyroscope`, Chronon does not create a local profile file.

### Authentication and upload failures

For a remote server, use its base URL and required credentials.
Use one of `CHRONON_PYROSCOPE_BASIC_AUTH=USER:PASSWORD` or
`CHRONON_PYROSCOPE_BEARER_TOKEN=TOKEN` in the profiler's environment.
`--pyroscope-tenant-id` sets `X-Scope-OrgID` for a multi-tenant server.
These options describe the upload connection, independently of application labels.

Uploads use a bounded queue. The default queue holds six windows and drops
the oldest when full. Repeated upload failures can therefore leave gaps in remote data.
A simultaneous local capture retains its own output.
Check warnings, server readiness, authentication, and the selected time range
when profiles are missing.
See [Pyroscope options](cli-reference.md#output-options) for timeouts, retries, and headers.

To connect profiles to traces, continue with the OpenTelemetry guide below.

---

## How to link Pyroscope profiles to OpenTelemetry spans

`--otel-context` adds `trace_id` and `span_id` labels to Pyroscope samples.
Grafana can use these labels to show a profile for a span in Tempo.
The feature requires Linux on x86-64 or ARM64 with glibc or musl and a supported Python runtime.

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
On ARM64, Chronon reads the thread layout from the target libc. If it cannot identify the layout, it omits the span labels.

---

## How to analyze a core dump

A Python process crashed and the OS wrote a core dump.
Use the saved memory image to inspect Python stacks at the time of the crash.

This feature is available on **Linux only**.

=== "Quick core triage"

    ```bash
    chronon dump --core /path/to/core
    ```

=== "Hybrid Python + native crash analysis"

    ```bash
    chronon dump --core /path/to/core --native --lib-method auto
    ```

Chronon reads the core file, finds Python runtime structures, and walks the saved frame chains.
The output shows thread stacks with function names, filenames, and line numbers.
Core dumps and live processes use the same stack capture code.

Use `--native` for hybrid Python and C stacks.
They show the call chain through native functions and Python frames.
This helps with extension crashes whose Python stack does not identify the native crash location.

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

You do not have to wait for a crash.
Use `gcore` to capture process memory without target termination:

```bash
gcore -o /tmp/core 12345
```

This creates `/tmp/core.12345`.
The target resumes after `gcore` completes.
See the [GDB gcore manual](https://sourceware.org/gdb/current/onlinedocs/gdb.html/gcore-man.html).
Use it to inspect a process with incorrect behavior.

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
`NT_FILE` note from the core file, which lists memory-mapped files. It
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
capture instead of system-wide core dumps.

You can combine core dump analysis with live profiling. If a process
crashes intermittently, use Chronon's live profiling (`run`) to
understand its normal behavior, then `dump --core` to understand the
crash. Same tool, same output format, same mental model.

---

## How to output to Firefox Profiler

Use Firefox Profiler for timelines, individual thread views, GIL/CPU markers, and interactive call trees.

```bash
chronon run --format gecko -o profile.gecko.json -- python3 pipeline.py
```

```
● Collected 200 sample records in 2.0s
● Writing to profile.gecko.json...
● Wrote profile to profile.gecko.json
  Open at: https://profiler.firefox.com/
```

To view the output, open
[profiler.firefox.com](https://profiler.firefox.com/) in your browser and
load the JSON file. The profiler runs entirely client-side. Your data
never leaves your machine.

Firefox Profiler shows colored timeline markers for GIL state, CPU activity, and garbage collection.
Select a time range to analyze that part of the capture.
Call tree, flamegraph, and marker views provide other ways to inspect the same data.

Chronon splits the sample count of each merged run between its first and
last timestamps. A selection with only one endpoint can overcount or
undercount samples. A selection strictly between them counts no samples from the run.

!!! tip

    Use `--gecko-skip-idle` to reduce the file size. Chronon skips stack
    samples that have neither the GIL flag nor the on-CPU flag.
    It keeps the thread-state markers.

!!! note

    With the default sampler, omit `--mode` or use `--mode wall` for Gecko
    output. Chronon collects full thread state for GIL, CPU, and GC markers.
    On Linux, `--perf` records CPU time only and does not accept `--mode`.

---

## How to output to Speedscope

Use Speedscope for its Sandwich view of a function's callers and callees.
Its Time Order view also shows changes during capture.

```bash
chronon run --format speedscope -o profile.speedscope.json -- python3 pipeline.py
```

Open the result at [Speedscope](https://www.speedscope.app/) or
install Speedscope locally. Like the Firefox Profiler, it runs
client-side.

Speedscope offers three views:

- **Time Order** shows stacks over time to identify patterns and phases.
- **Left Heavy** groups identical stacks to show hotspots.
- **Sandwich** shows the callers and callees of a selected function.

---

## How to analyze profiles with pprof

You want to inspect hot functions with `go tool pprof`.
Chronon writes the profile as a gzip-compressed protobuf file.
The commands below use `pipeline.py` as the application entry point.
Replace it with your own script:

```bash
chronon run --mode cpu --format pprof -o profile.pb.gz -- python3 pipeline.py
```

With Go installed, inspect hot functions in the terminal:

```bash
go tool pprof -top profile.pb.gz
```

For the browser interface's graph view, also install Graphviz so `dot` is on `PATH`.
See the [pprof prerequisites](https://github.com/google/pprof#building-pprof).
Start a local viewer:

```bash
go tool pprof -http=127.0.0.1:8080 profile.pb.gz
```

The profile includes sample counts and estimated time in nanoseconds.
CPU captures use the `cpu` time type. Wall captures use `wall`.
Time estimates depend on the achieved sample interval.

To inspect counts instead of time, select the `samples` value:

```bash
go tool pprof -sample_index=samples -top profile.pb.gz
```

You can also convert a binary capture or merge several captures:

```bash
chronon replay profile.bin -f pprof -o replay.pb.gz
chronon replay rank0.bin rank1.bin --merge -f pprof -o merged.pb.gz
```

CLI replay currently labels pprof time as `wall`, even for CPU captures.
Replay retains the captured sample selection, but does not infer the original mode.
For a pprof file with a `cpu` time label, capture directly with `--mode cpu -f pprof`.

Linux perf capture also supports `-f pprof`.
Local pprof output aggregates identical stacks across threads and processes.
It omits process IDs, thread IDs, status flags, and custom capture labels.
For a timeline or phase analysis, retain a binary capture and use
[LLM Support](llm-support.md), Firefox Profiler, or Speedscope.

---

## How to capture binary profiles for later analysis

You want low-overhead production capture or several output formats from one session.
For CPU activity markers in Firefox Profiler, use `--mode all` during
binary capture. The default wall mode omits CPU state. Replay cannot
recover it.

```bash
chronon run --mode all --format binary -o profile.bin -- python3 pipeline.py
```

Use replay or the Python API to read a binary profile.
The capture loop does not need visualization data structures.
The format uses delta compression for timestamps and string/frame tables.
Chronon also applies zstd compression by default.

Use binary capture to reduce profiler overhead and retain data for later analysis.
One capture can produce both a flamegraph and a Gecko profile.
To disable compression, pass `--binary-compression false`.

To turn a captured binary profile into any other format later, use
`chronon replay`:

```bash
# Render the same capture into multiple visualizations
chronon replay profile.bin -o profile.svg
chronon replay profile.bin --format gecko       -o profile.gecko.json
chronon replay profile.bin --format speedscope  -o profile.speedscope.json
chronon replay profile.bin --format stackcollapse -o profile.folded
```

Replay sends progress to **stderr** and metadata to **stdout**.
The output file contains the profile data. Use `-o` to select that file.
Pass `--full-filenames` to retain full paths in the output.
This helps when several modules share a filename.

To inspect hot frames and time ranges as JSON, see
[LLM Support](llm-support.md).

### Binary format compatibility

The current CLI and Python API read only binary format v5.
They reject older binary formats, such as v3 and v4.
The format version differs from the Chronon release version and the target Python version.

Keep the Chronon release version with archived captures.
For an older capture, use the version that created it to export a viewable format:

```bash
/path/to/original/chronon replay old-profile.bin -f speedscope -o old-profile.speedscope.json
```

A newer Chronon executable does not automatically convert an older binary format.
A filename or compression change does not change the format version.
For the current layout, see [Binary Profile Format](../internals/binary-format.md).

---

## How to profile an application in a container

Your Python application runs in a Linux container with its own PID and mount namespaces.
Chronon must use a PID visible in its own namespace.
The PID inside the container can differ from the PID on the host.

### Capture from the Linux host

List the processes in a local Docker container named `my-app`:

```bash
docker top my-app -eo pid,comm,args
```

Select the Python application's PID from that list.
Replace `12345` below with that host PID.
A container's initial process can be a shell or supervisor instead of Python.
Use the selected host PID for capture and dumps:

```bash
sudo chronon run --pid 12345 --duration 30s -f binary -o container.bin
sudo chronon dump --pid 12345 --locals
```

These commands must run on the Linux host that runs the container.
A remote Docker client or a macOS Docker Desktop client does not share that host's PID namespace.

Chronon translates Python thread IDs from the target's namespace to host thread IDs.
It reads mapped Python executables and libraries through the target's filesystem.
Stack dumps also read source files from the target's root.
You do not need to copy container libraries to identical paths on the host.
Source context still requires the source files to exist inside the target's filesystem.

### Capture inside a container

Prepare an application image that contains the Chronon CLI and your application's dependencies.
Install a published `chronon-profiler` package, or use the
[source build instructions](https://github.com/hudson-trading/chronon#build-from-source)
before you prepare the image.
The CLI must match the container's architecture and C library.
For a musl-only image such as Alpine, use a static musl CLI or a source build for that image.
Use the application's container PID when Chronon runs in that same PID namespace.
For an image named `my-app-with-chronon`, launch the application under Chronon:

```bash
docker run --rm --cap-add SYS_PTRACE \
  -v "$PWD":/work -w /work my-app-with-chronon \
  chronon run -f binary -o container.bin -- python app.py
```

The example expects `app.py` in the current directory.
The bind mount retains `container.bin` after the container exits.

A target that is already active also requires access under the host's ptrace policy.
User namespaces, procfs restrictions, and seccomp policies can deny that access.
The profiler's seccomp policy must permit the required memory and ptrace syscalls.
See [Docker capabilities](https://docs.docker.com/engine/containers/run/#runtime-privilege-and-linux-capabilities)
and [seccomp profiles](https://docs.docker.com/engine/security/seccomp/).
Linux perf capture has separate permission and resource requirements.
See [Platform permissions](#how-to-set-up-platform-permissions).

---

## How to set up platform permissions

Chronon reads the target process's memory to capture stack traces. This
requires elevated permissions on most operating systems. Attach
permissions are the single most common setup issue. If Chronon cannot
attach, the OS is almost certainly blocking it.

### Linux

Chronon uses `process_vm_readv` and `ptrace` to read the target
process's memory. The default Yama ptrace scope of 1 restricts ptrace access to parent
processes, which means Chronon cannot attach to arbitrary
processes by default.

Perf mode (`chronon run --perf`) uses Linux perf events.
It usually needs `kernel.perf_event_paranoid=-1`, root, or CAP_PERFMON.
The perf memory-lock budget (`kernel.perf_event_mlock_kb`) or an oversized `--native-stack-size` can also limit capture.
If only kernel stacks fail, pass `--kernel false` to collect user-space stacks.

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

Chronon uses `task_for_pid()` to access the target process.
Access can require root, the `com.apple.security.cs.debugger` entitlement, or a change to System Integrity Protection.
A change to System Integrity Protection reduces system security.

The simplest approach is to run with `sudo`:

```bash
sudo chronon run --pid 12345
```

On macOS, stop native capture with Ctrl-C or SIGTERM.
If SIGKILL stops Chronon during a target thread's suspension, Mach does not release that thread's suspend count.
The target thread can remain stopped.

---

## How to use the control channel for runtime commands

Use the control channel for snapshots, pause and resume commands, or a stop command during a long capture.

The `--control` flag prepares a channel that accepts commands from external
processes while profiling continues uninterrupted.

### Fire-and-forget with FIFOs

A named pipe (FIFO) is the simplest option. Write a command. Chronon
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
| `disable` | Pause sample collection. Samples are discarded until `enable` |

When `--subprocesses` is enabled, send commands to the root control channel.
Snapshots, pause, and resume apply to all attached worker profilers. A worker
attached during a pause starts paused. With `--merge`, a snapshot combines
the workers' data into one output file. Otherwise each worker writes its own
snapshot.

Replies report how many workers acknowledged the command and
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
flamegraphs, or unexpectedly high failure rates. Enable verbose logging for detailed capture diagnostics:

```bash
RUST_LOG=debug chronon run --pid 12345
```

**"Permission denied"** means the OS denies access. For normal
sampling this usually means ptrace restrictions. For `--perf` it usually
means Linux perf permissions such as `kernel.perf_event_paranoid`,
CAP_PERFMON, or the perf memory-lock budget. See
[How to set up platform permissions](#how-to-set-up-platform-permissions)
above for the one-time fix.

**"Chronon couldn't start `<program>`."** means Chronon cannot execute the target command. Fix the command path, executable bit, or environment.
This is not a Linux perf or ptrace permission failure.

**"The target process did not expose a supported Python runtime."** means Chronon cannot find a supported Python runtime.
The target can use an older Python version or an unpatched CPython 3.12 build.
The runtime can also lack completed initialization.
With `run --`, Chronon waits for initialization automatically.
For PID attachment, check the target's Python version.

**No samples / no output** means Chronon produced no replayable output
samples. It removes stale output at that path so an old profile cannot appear to be the new result. Try a longer duration, a lower rate, or profile while
the target is active. In `--perf`, this can mean the target was idle, asleep, or blocked for the whole run because perf samples CPU time
only. It can also mean perf events were recorded but stacks were filtered
or truncated. Retry with `--show-stats`, check Python perf support for
attach targets, or lower `--native-stack-size`.

**High failed sample count** is normal for programs with deep recursion,
rapid generator/coroutine switching, or heavy asyncio code. The profiler
reads stacks while the target runs and discards inconsistent reads. Use
`--show-stats` to see a detailed error breakdown. If `Incomplete walk`
errors are significant for your workload, switch to blocking mode (see
[How to use blocking mode](#how-to-use-blocking-mode-for-consistent-stacks))
which eliminates torn stacks at the cost of slightly higher overhead.

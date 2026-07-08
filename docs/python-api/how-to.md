# Python API How-To Guides

Practical recipes for common profiling tasks. Each section addresses a
specific goal; jump to whichever one matches your situation.

Unlike the [Tutorial](tutorial.md), which walks through a single
end-to-end workflow, these guides are independent. You can read them in
any order. Each one starts with the problem, shows the code, and
explains what is happening and why.

For the full API surface, see the [Reference](reference.md). For
background on how the API's pieces fit together, see
[Concepts](concepts.md).

---

## How to profile a process from a Python script

This is the most fundamental operation: you have a running Python process
(or you are about to launch one) and you want to collect a profile
entirely from Python, without touching the CLI.

**If you already know the PID**; perhaps you found it with `ps`,
`pgrep`, or from your process manager:

```python
import chronon

job = chronon.profile_process(
    pid=12345,
    output_path="profile.bin",
    duration_secs=10.0,
)
result = job.wait(timeout=30.0)
print(f"Collected {result.sample_count} samples in {result.duration_secs:.1f}s")
```

`profile_process()` launches a background sampling thread and returns a
`ProfileProcessJob` immediately. The `wait()` call blocks until profiling
finishes and returns a `ProfileRunResult` with the sample count, duration,
and output path. The target process keeps running normally the whole
time; it is not paused, restarted, or modified in any way.

The binary file is self-contained: it includes every sample, every
thread's status flags (GIL, CPU, GC, exception), every frame in every
stack, and metadata like the target's Python version and the sample
interval. You can copy it to another machine and analyze it later.

**If you are launching the process yourself**; in a test harness, a
benchmark runner, or a CI job; start it first, then attach:

```python
import subprocess, time, chronon

proc = subprocess.Popen(["python3", "my_script.py"])
time.sleep(0.1)  # let the interpreter initialize

job = chronon.profile_process(
    pid=proc.pid,
    output_path="profile.bin",
    duration_secs=30.0,
)
result = job.wait(timeout=60.0)
proc.wait()
```

The `time.sleep(0.1)` gives the target a moment to initialize its Python
runtime. Chronon needs to read CPython's internal data structures, so
the interpreter must be past its earliest initialization phase. In
practice, 100 ms is more than enough. If you want to be safe, you can
use `is_python_process()` in a retry loop instead:

```python
import chronon, time

for _ in range(50):  # up to 5 seconds
    if chronon.is_python_process(proc.pid):
        break
    time.sleep(0.1)
else:
    raise RuntimeError("Target never became a Python process")
```

**If you need higher resolution**, lower the sample interval. The
default is 1000 us (1 ms), which gives 1,000 samples per second. Going
to 100 us captures finer-grained detail at the cost of more data and
slightly more overhead:

```python
job = chronon.profile_process(
    pid=proc.pid,
    output_path="profile.bin",
    duration_secs=10.0,
    sample_interval_us=100,  # 10 kHz
)
```

Lower intervals produce larger profile files and put more load on the
profiler process (not the target; the target is read from the outside
and does not notice). For most workloads, the default 1 kHz is a good
balance between accuracy and cost. Go higher when you need to
distinguish events that happen within a few milliseconds of each other.

!!! tip

    If `result.sample_count` is zero, check that the target is still
    alive and that you have ptrace permissions;
    see [Platform permissions](../guide/how-to.md#how-to-set-up-platform-permissions).
    On Linux, `ptrace` access may be restricted by the Yama security
    module. Running `echo 0 | sudo tee /proc/sys/kernel/yama/ptrace_scope`
    relaxes this for the current boot.

---

## How to profile the current process

Use `profile_self()` as a context manager to profile the calling process
itself. This is handy for benchmarks and test harnesses:

```python
import time
import chronon

with chronon.profile_self("self.bin", interval_us=1_000) as job:
    deadline = time.monotonic() + 1.0
    while time.monotonic() < deadline:
        _ = sum(range(10000))

# After the context manager exits, the file is ready
profile = chronon.read_profile("self.bin")
print(f"Captured {profile.sample_count} samples")
```

`profile_self()` calls `profile_process(os.getpid(), duration_secs=None, ...)`
and automatically cancels and waits on exit. You get a
`ProfileProcessJob` as the context variable, which you can also poll or
cancel early if needed.

---

## How to cancel a running profile early

Sometimes you want to start profiling with a long duration limit but
stop early when a condition is met:

```python
import chronon

job = chronon.profile_process(pid, "out.bin", duration_secs=300.0)

# ... some time later, you decide profiling has run long enough
job.cancel()
result = job.wait(timeout=10.0)
print(f"State: {job.poll()}, samples: {result.sample_count}")
```

`cancel()` requests early termination. The profiler stops sampling and
writes whatever it has collected so far. `wait()` returns the final
result. The output file is complete and loadable; it just contains
fewer samples than if you had let it run to completion.

---

## How to find out why your program is slow

You have a profile. Now you want to know where the time went. Iterate
over the profile's samples to build the aggregation you need.

### Self time: finding the expensive lines

Self time counts only the **leaf frame** (the innermost, currently
executing function) of each sample. This tells you where the CPU is
actually spending cycles, excluding time in callees. Self time is
typically the most actionable metric for optimization: a line with high
self time is either doing expensive work directly or calling into a
native extension.

```python
import chronon
from collections import Counter

profile = chronon.read_profile("profile.bin")
line_times = Counter()
interval_us = profile.sample_interval_us
assert interval_us is not None

for sample in profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    if "my_module.py" in leaf.file:
        line_times[leaf.line] += interval_us

print("Hottest lines (self time):")
for line, time_us in line_times.most_common(10):
    print(f"  line {line:4d}: {time_us / 1000:8.1f}ms self")
```

For a broader view, compute cumulative times (every frame on the stack
gets credit):

```python
cumulative = Counter()
interval_us = profile.sample_interval_us
assert interval_us is not None
for sample in profile:
    seen = set()
    for frame in sample:
        if "my_module.py" in frame.file and frame.line not in seen:
            cumulative[frame.line] += interval_us
            seen.add(frame.line)

print("\nCumulative time:")
for line, time_us in cumulative.most_common(10):
    print(f"  line {line:4d}: {time_us / 1000:8.1f}ms cumulative")
```

!!! note "Cumulative vs self time"

    If a function `foo()` calls `bar()`, and a sample catches the CPU
    inside `bar`, both `foo` and `bar` get cumulative time credit (they
    are both on the stack), but only `bar` gets self time credit (it is
    the leaf frame). Use cumulative time to find the *responsible*
    functions. Use self time to find the *expensive* lines.

    For a deeper explanation, see [Concepts: Cumulative time vs self
    time](concepts.md#cumulative-time-vs-self-time).

### Custom aggregations

For more complex analysis; building per-thread timelines, correlating
state flags with stack content, or implementing your own logic;
iterate over the profile directly:

```python
import chronon
from collections import Counter

profile = chronon.read_profile("profile.bin")
func_counter = Counter()

for sample in profile:
    if len(sample) == 0:
        continue
    # Count every function on the stack (cumulative)
    seen = set()
    for frame in sample:
        key = (frame.file, frame.function, frame.line)
        if key not in seen:
            func_counter[key] += 1
            seen.add(key)

print("Top functions by cumulative sample count:")
for (file, func, line), count in func_counter.most_common(10):
    pct = count / profile.sample_count * 100
    print(f"  {pct:5.1f}%  {func} ({file}:{line})")
```

---

## How to understand whether your code is CPU-bound or I/O-bound

You know your program is slow but you are not sure if it is spending
time computing or waiting. This distinction matters because the fix is
completely different: CPU-bound code needs algorithmic improvements or
offloading to C/Rust, while I/O-bound code needs async patterns, better
batching, or faster backends.

!!! important "The `on_cpu` flag requires CLI `--mode all`"
    The `on_cpu` flag is only populated when the profile is captured with
    the CLI's `--mode all` (e.g.
    `chronon run --mode all --format binary -o profile.bin -- python app.py`).
    The Python API's `SamplingMode.All` populates `has_gil` but does
    **not** query per-thread CPU state, so `on_cpu` will always be `False`.
    If you need CPU detection from the Python API, use
    `SamplingMode.CpuOnly` to filter for on-CPU samples at capture time.

Capture a profile with state flags using the CLI, then iterate over
samples and count the flags:

```python
import chronon

profile = chronon.read_profile("profile.bin")  # captured with --mode all
total = profile.sample_count or 1

on_cpu = sum(1 for s in profile if s.on_cpu)
gil_held = sum(1 for s in profile if s.has_gil)
in_gc = sum(1 for s in profile if s.in_gc)

cpu_pct = on_cpu / total * 100
gil_pct = gil_held / total * 100
gc_pct = in_gc / total * 100

print(f"Total samples: {total}")
print(f"On CPU:        {cpu_pct:.1f}%")
print(f"Holding GIL:   {gil_pct:.1f}%")
print(f"In GC:         {gc_pct:.1f}%")
print(f"Idle/IO:       {100 - cpu_pct:.1f}%")
```

Here is how to interpret the numbers:

- **High `on_cpu` (>80%)**: The program is compute-bound. Look for hot
  loops, expensive expressions, or functions that could be rewritten
  in C/Rust or replaced with a faster library.
- **Low `on_cpu` (<20%)**: The program is I/O-bound or lock-bound.
  Profiling in wall-clock mode (`SamplingMode.All`) will show you where
  threads are blocked. Common culprits: network calls, disk I/O, database
  queries, `time.sleep()`, and lock acquisition.
- **High `gil_held` with low `on_cpu`**: Classic GIL contention pattern.
  Threads hold the GIL but aren't doing useful work; they're waiting
  for I/O to complete while preventing other threads from running.
- **Non-trivial `in_gc`**: Garbage collection is taking measurable
  time. Consider tuning the GC thresholds or reducing object allocation
  rates.

To get a profile that *only* contains CPU samples; filtering out all
the I/O noise; use `SamplingMode.CpuOnly`:

```python
from collections import Counter

job = chronon.profile_process(
    pid=12345,
    output_path="cpu_only.bin",
    duration_secs=10.0,
    mode=chronon.types.SamplingMode.CpuOnly,
)
result = job.wait(timeout=30.0)

cpu_profile = chronon.read_profile("cpu_only.bin")
line_times = Counter()
interval_us = cpu_profile.sample_interval_us
assert interval_us is not None
for sample in cpu_profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    if "my_module.py" in leaf.file:
        line_times[leaf.line] += interval_us

for line, time_us in line_times.most_common(5):
    print(f"  line {line}: {time_us / 1000:.0f}ms on-CPU self time")
```

This strips sleeps, I/O waits, and lock contention from the profile so
you see only compute hotspots.

See [Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state) for the full picture
on when to use each mode.

---

## How to diagnose GIL contention in multithreaded code

Your multithreaded Python program is not scaling with thread count. You
added more threads, but throughput did not improve; or got worse. You
suspect the GIL.

### Collect a GIL-focused profile

Profile in `GilOnly` mode to collect only the samples where threads are
holding the GIL:

```python
import chronon

job = chronon.profile_process(
    pid=12345,
    output_path="gil.bin",
    duration_secs=10.0,
    mode=chronon.types.SamplingMode.GilOnly,
)
result = job.wait(timeout=30.0)
```

In this mode, Chronon only records a sample when a thread is holding the
GIL at the moment of sampling. Threads that are blocked on I/O,
sleeping, or running GIL-released C code are excluded. The resulting
profile shows you exactly what code is running under the GIL.

### Analyze the contention picture

For the deepest contention analysis, capture with the CLI's `--mode all`
to get full state flags (`on_cpu`, `has_gil`, `gil_requested`) alongside
the GIL filter:

```bash
chronon run --mode all --format binary -o profile_all.bin -p $PID
```

Then analyze the profile:

```python
profile = chronon.read_profile("profile_all.bin")  # captured with CLI --mode all
total = profile.sample_count or 1

on_cpu = sum(1 for s in profile if s.on_cpu)
has_gil = sum(1 for s in profile if s.has_gil)

print(f"Total samples:            {total}")
print(f"Holding GIL:              {has_gil / total * 100:.1f}%")
print(f"On CPU while holding GIL: {on_cpu / total * 100:.1f}%")
```

The combination of these numbers tells a story:

- **High `has_gil` + high `on_cpu`**: Threads are actively
  computing and fighting over the GIL. This is the textbook contention
  scenario. Consider moving hot code to C extensions that release the
  GIL, or using `multiprocessing` instead of `threading`.
- **High `has_gil` + low `on_cpu`**: Threads hold the GIL but
  are not doing useful work with it; they are blocked on I/O or
  sleeping while preventing other threads from running. This often
  happens with blocking network calls that do not release the GIL.
- **Low `has_gil`**: GIL contention is not your bottleneck.
  Look elsewhere.

### Find which lines hold the GIL the longest

Use the `GilOnly` profile captured above to find the hottest lines:

```python
from collections import Counter

gil_profile = chronon.read_profile("gil.bin")
line_times = Counter()
interval_us = gil_profile.sample_interval_us
assert interval_us is not None
for sample in gil_profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    line_times[leaf.line] += interval_us

print("\nHottest lines under GIL (self time):")
for line, time_us in line_times.most_common(5):
    print(f"  line {line}: {time_us / 1000:.0f}ms under GIL")
```

Because the profile was collected in `GilOnly` mode, every sample
represents time spent holding the GIL. The line times directly show
you which code is the biggest GIL consumer. These are your
optimization targets; either make them faster, or restructure them to
release the GIL (e.g., by offloading work to a C extension or using
`concurrent.futures.ProcessPoolExecutor`).

!!! tip

    If you just want a quick GIL check without switching modes, capture
    with the CLI's `--mode all` and count the `has_gil` flags across
    samples (see [CPU-bound vs I/O-bound](#how-to-understand-whether-your-code-is-cpu-bound-or-io-bound)
    for the pattern). The `GilOnly` mode is for when you want to focus
    your entire analysis on GIL behavior.

---

## How to profile code that uses C extensions

When time disappears into NumPy, OpenSSL, lxml, or any other compiled
extension, a Python-only profile shows a single opaque frame at the
call site; you see that your code called `np.dot()`, but not what
happens inside it. Enable native unwinding to see the C stack frames
underneath:

```python
import chronon

job = chronon.profile_process(
    pid=12345,
    output_path="native.bin",
    duration_secs=10.0,
    native=True,
)
result = job.wait(timeout=30.0)
```

With `native=True`, Chronon unwinds both the Python stack and the native
(C/C++/Rust) stack for each sample, then merges them into a single
unified call tree. The result is a profile where you can trace execution
from your Python code, through the CPython interpreter, into the
compiled extension, and down to individual C functions.

### Reading the results

```python
profile = chronon.read_profile("native.bin")
for sample in profile:
    if len(sample) == 0:
        continue
    print(f"Thread {sample.thread_id} ({len(sample)} frames):")
    for frame in sample:
        native_tag = " [native]" if frame.file.startswith("/") else ""
        print(f"  {frame.function} @ {frame.file}:{frame.line}{native_tag}")
    break  # just show the first sample
```

Native frames typically have file paths pointing to shared libraries
(like `/usr/lib/libpython3.12.so` or `/usr/lib/libblas.so`) while Python
frames point to `.py` files. You will see function names like
`ZSTD_compressBlock_fast`, `cblas_dgemm`, or `SSL_do_handshake`
alongside your Python code.

### When to use native profiling

Use native unwinding when:

- **Time vanishes into C extensions**: If self-time analysis shows little
  self time at a call site that you know is expensive, the time is inside
  a compiled extension.
- **You are debugging a C extension you wrote**: See exactly which C
  functions are hot without switching to a separate C profiler.
- **You want a complete picture**: Sometimes it helps to see the
  CPython interpreter overhead (bytecode dispatch, attribute lookup,
  method resolution) alongside your Python code.

!!! warning

    Native unwinding has higher overhead than Python-only profiling and
    produces larger profile files. It also requires debug symbols or
    frame pointers in the target's shared libraries to produce useful
    function names (otherwise you will see hex addresses). Use it when
    you specifically need to see inside compiled code, not as a blanket
    default.

    See [Native Profiling](../guide/concepts.md#native-stack-unwinding) for details on
    platform requirements and symbol resolution.

---

## How to compare two profiles for regression detection

You have a "before" profile and an "after" profile; maybe you
refactored a function, upgraded a dependency, or changed a configuration;
and you want to know if things got faster, slower, or stayed the
same.

State flags (`on_cpu`, `has_gil`, `in_gc`) are only available in profiles
captured with the CLI's `--mode all`. If you captured with `--mode all`,
you can compare runtime characteristics:

```python
import chronon
from collections import Counter

before = chronon.read_profile("before.bin")  # captured with --mode all
after = chronon.read_profile("after.bin")    # captured with --mode all

def compute_stats(profile):
    total = profile.sample_count or 1
    return {
        "total": total,
        "cpu": sum(1 for s in profile if s.on_cpu) / total * 100,
        "gil": sum(1 for s in profile if s.has_gil) / total * 100,
        "gc": sum(1 for s in profile if s.in_gc) / total * 100,
    }

bs = compute_stats(before)
as_ = compute_stats(after)

# Compare runtime characteristics
print(f"{'Metric':<20} {'Before':>8} {'After':>8}")
print(f"{'CPU %':<20} {bs['cpu']:>7.1f}% {as_['cpu']:>7.1f}%")
print(f"{'GIL held %':<20} {bs['gil']:>7.1f}% {as_['gil']:>7.1f}%")
print(f"{'GC %':<20} {bs['gc']:>7.1f}% {as_['gc']:>7.1f}%")
```

For line-level comparison, normalize self times to percentages so
profiles of different lengths are comparable:

```python
def self_line_times(profile, source_file):
    times = Counter()
    interval_us = profile.sample_interval_us
    if interval_us is None:
        raise ValueError("profile has no sample interval")
    for sample in profile:
        if len(sample) == 0:
            continue
        leaf = sample[0]
        if source_file in leaf.file:
            times[leaf.line] += interval_us
    return times

bt = before.sample_count or 1
at = after.sample_count or 1
before_times = self_line_times(before, "my_module.py")
after_times = self_line_times(after, "my_module.py")

# Normalize to percentages
before_interval_us = before.sample_interval_us
after_interval_us = after.sample_interval_us
assert before_interval_us is not None and after_interval_us is not None
before_total_us = bt * before_interval_us
after_total_us = at * after_interval_us

before_pct = {ln: t / before_total_us * 100 for ln, t in before_times.items()}
after_pct = {ln: t / after_total_us * 100 for ln, t in after_times.items()}

# Find significant changes
all_lines = set(before_pct) | set(after_pct)
changes = []
for ln in all_lines:
    b = before_pct.get(ln, 0.0)
    a = after_pct.get(ln, 0.0)
    delta = a - b
    if abs(delta) > 0.5:  # only show changes > 0.5 percentage points
        changes.append((ln, b, a, delta))

changes.sort(key=lambda x: abs(x[3]), reverse=True)

print("\nLines with significant changes:")
for ln, b, a, delta in changes[:10]:
    direction = "SLOWER" if delta > 0 else "faster"
    print(f"  line {ln}: {delta:+5.1f}pp  ({direction})")
    print(f"       before: {b:.1f}%  after: {a:.1f}%")
```

The key insight is **normalization**: profiles collected over different
durations have different absolute time values, so you must convert to
percentages before comparing. A function that took 200 ms in a 2-second
profile and 400 ms in a 4-second profile is not a regression; it is
10% of total time in both cases.

!!! tip "CI integration"

    You can use this comparison pattern in CI to catch performance
    regressions automatically. Profile your benchmark suite before and
    after the change, compare the results, and fail the build if any
    line exceeds a threshold. See [How to integrate profiling into
    CI](#how-to-integrate-profiling-into-a-ci-pipeline) below.

---

## How to capture and analyze per-opcode hotspot data

Standard profiling tells you which lines are hot. Opcode profiling goes
one level deeper: it tells you which *bytecode operations* on those lines
are expensive. This is useful when a single line contains multiple
operations (e.g., `result = a.process(x) + b.transform(y)`) and you want
to know which part is slow.

### Collecting opcode data

Enable opcode capture at profile time:

```python
import chronon

job = chronon.profile_process(
    pid=12345,
    output_path="opcodes.bin",
    duration_secs=10.0,
    opcodes=True,
)
result = job.wait(timeout=30.0)
```

The `opcodes=True` flag tells Chronon to record the bytecode opcode
being executed in each frame at the time of sampling. This adds a small
amount of overhead and makes the profile file slightly larger.

### Analyzing opcode data

```python
profile = chronon.read_profile("opcodes.bin")

if not profile.has_opcodes():
    print("This profile does not contain opcode data.")
```

Inspect opcode data from raw samples:

```python
for sample in profile:
    for frame in sample:
        if frame.opcode is not None and "my_module.py" in frame.file:
            print(f"  {frame.file}:{frame.line}  opcode={frame.opcode}  "
                  f"col={frame.column}-{frame.end_column}")
    break
```

The column offsets are 0-indexed byte offsets in UTF-8, matching
CPython's code object conventions. Combined with the opcode, they let
you pinpoint exactly which expression on a line is hot.

---

## How to reduce failed samples with blocking mode

If your profile has many failed or inconsistent samples; common with
deep recursion, rapid coroutine switching, or heavy asyncio code;
switch to blocking mode.

### Why samples fail

In non-blocking mode (the default), Chronon reads the target's memory
while the target is still running. This means the target can change its
stack between the time Chronon reads the frame pointer and the time it
follows that pointer to read the frame data. When this happens, Chronon
detects the inconsistency and discards the sample.

For most workloads this is fine; the vast majority of samples succeed,
and a few dropped samples have negligible statistical impact. But in
certain scenarios the failure rate climbs:

- **Deep recursion** (thousands of frames): more frames means more
  memory reads, which means a longer window for the target to modify
  its stack.
- **Rapid coroutine switching** (asyncio with many tasks): the
  scheduler frequently rewrites frame chains.
- **Very high sample rates** (10 kHz+): more attempts per second means
  more chances to hit a race.

### Using blocking mode

Blocking mode briefly suspends target threads during each sample to get
an atomic snapshot:

```python
import chronon

job = chronon.profile_process(
    pid=12345,
    output_path="profile.bin",
    duration_secs=10.0,
    blocking=True,
)
result = job.wait(timeout=30.0)
print(f"Collected {result.sample_count} samples (blocking mode)")
```

Compare the sample count with and without blocking. If non-blocking
gives you significantly fewer samples than expected (expected =
`duration_secs / sample_interval_us * 1e6`), blocking mode will fill the
gaps.

!!! warning

    Blocking mode introduces a small pause per sample in the target
    process. At the default 1 kHz sample rate, each thread is paused for
    a few microseconds every millisecond; this is usually
    imperceptible. But at very high rates (10 kHz+) or with many
    threads, the cumulative effect can perturb timing-sensitive code.
    Use blocking mode when non-blocking results are unreliable, not as
    a blanket default.

    See [Blocking vs Non-blocking](../internals/blocking-mode.md) for
    the full technical details on how blocking mode works.

You can combine blocking with any other option:

```python
job = chronon.profile_process(
    pid=12345,
    output_path="profile.bin",
    duration_secs=10.0,
    blocking=True,
    native=True,
    mode=chronon.types.SamplingMode.CpuOnly,
)
```

---

## How to export profile data for external tools

You have a profile and you want to feed it into
[flamegraph.pl](https://github.com/brendangregg/FlameGraph),
[Speedscope](https://www.speedscope.app/), or another visualization
tool that reads the standard collapsed stack format.

### Exporting collapsed stacks

```python
import chronon
from collections import Counter

profile = chronon.read_profile("profile.bin")

# Build collapsed stacks from raw samples
stacks = Counter()
for sample in profile:
    if len(sample) == 0:
        continue
    frames = ";".join(
        f"{frame.function} ({frame.file}:{frame.line})"
        for frame in reversed(list(sample))
    )
    stacks[frames] += 1

with open("profile.folded", "w") as f:
    for stack, count in stacks.items():
        f.write(f"{stack} {count}\n")
```

Each line in the output has a semicolon-separated stack and a count of
how many samples had that exact stack. This is the standard format used by
Brendan Gregg's [FlameGraph](https://github.com/brendangregg/FlameGraph)
tool:

```bash
flamegraph.pl profile.folded > profile.svg
```

Or drag the `.folded` file into
[speedscope](https://www.speedscope.app/) in your browser.

### Custom analysis on collapsed stacks

The collapsed stacks built above are also a convenient starting point
for custom analysis:

```python
total_samples = sum(stacks.values())

# Find the most common stack pattern
top_stack = max(stacks, key=stacks.get)
print(f"Most common stack ({stacks[top_stack]} samples, "
      f"{stacks[top_stack] / total_samples * 100:.1f}%):")
for frame in top_stack.split(";"):
    print(f"  {frame}")

# Count how many unique stack patterns exist
print(f"\nUnique stack patterns: {len(stacks)}")

# Find stacks that contain a specific function
target_func = "process_batch"
matching = {k: v for k, v in stacks.items() if target_func in k}
matching_count = sum(matching.values())
print(f"\nStacks containing '{target_func}': {matching_count} samples "
      f"({matching_count / total_samples * 100:.1f}%)")
```

### Other export formats

For Gecko (Firefox Profiler) and Speedscope JSON exports, use the CLI:

```bash
chronon replay --format gecko profile.bin -o profile.gecko.json
chronon replay --format speedscope profile.bin -o profile.speedscope.json
```

See [Output Formats](../guide/concepts.md#output-formats) for details on all
supported formats and their trade-offs.

---

## How to take snapshots during profiling

You have a long-running profiling session and you want to capture
periodic checkpoints without stopping collection. Maybe you are
profiling a training loop and want to compare early iterations against
later ones, or you want to grab the current state on demand while the
session continues.

### Taking snapshots

The `snapshot()` method on `ProfileProcessJob` captures a point-in-time
snapshot of all data collected so far and writes it to disk. Profiling
continues uninterrupted after each snapshot.

```python
import chronon
import time

job = chronon.profile_process(
    pid=12345,
    output_path="profile.bin",
    duration_secs=60.0,
)

# Let some data accumulate, then snapshot
time.sleep(10.0)
snap1 = job.snapshot()  # => profile.001.bin

time.sleep(10.0)
snap2 = job.snapshot()  # => profile.002.bin

# Each snapshot is a valid, loadable profile
p1 = chronon.read_profile(snap1)
p2 = chronon.read_profile(snap2)
print(f"After 10s: {p1.sample_count} samples")
print(f"After 20s: {p2.sample_count} samples")

result = job.wait(timeout=120.0)
```

### Auto-generated vs explicit filenames

If you call `snapshot()` without an argument, filenames are generated
sequentially from the job's output path:

| Output path | Snapshot 1 | Snapshot 2 |
|-------------|------------|------------|
| `profile.bin` | `profile.001.bin` | `profile.002.bin` |
| `output.bin` | `output.001.bin` | `output.002.bin` |

You can also pass an explicit path:

```python
snap = job.snapshot("checkpoint_epoch3.bin")  # => checkpoint_epoch3.bin
```

### Comparing snapshots

Since each snapshot is a valid profile, you can compare them to
understand how behavior changes over time:

```python
from collections import Counter

def top_functions(profile, n=5):
    counts = Counter()
    for sample in profile:
        if len(sample) == 0:
            continue
        counts[sample[0].function] += 1
    return counts.most_common(n)

p1 = chronon.read_profile(snap1)
p2 = chronon.read_profile(snap2)

print("Early phase:")
for func, count in top_functions(p1):
    print(f"  {func}: {count}")

print("Later phase:")
for func, count in top_functions(p2):
    print(f"  {func}: {count}")
```

!!! note

    Snapshots capture *all* data from the start of profiling, not just
    the data since the last snapshot. Each snapshot is independently
    loadable and contains the complete history up to that point. Later
    snapshots are supersets of earlier ones.

!!! warning

    Calling `snapshot()` after the profiling job has finished raises
    `RuntimeError`. Check `job.done` before snapshotting if the job
    might have completed.

The CLI provides the same capability through the `--control` channel's
`snapshot` command; see
[How-To: Use the control channel](../guide/how-to.md#how-to-use-the-control-channel-for-runtime-commands).

---

## How to stream live data without saving to disk

Sometimes you do not want a file on disk. You want to observe a process
in real time; for monitoring, for a watchdog, or for a custom analysis
loop.

### Basic streaming

`stream_process()` returns an iterator of `SampleRecord` objects, each
containing one tick's worth of thread snapshots:

```python
import chronon

with chronon.stream_process(
    pid=12345,
    sample_interval_us=5_000,
    duration_secs=10.0,
) as records:
    for record in records:
        for thread in record.threads:
            top = thread.frames[0].function if thread.frames else "(idle)"
            cpu = "CPU" if thread.on_cpu else "---"
            gil = "GIL" if thread.has_gil else "---"
            print(f"  t={record.timestamp_us}  thread={thread.id}  "
                  f"{cpu}  {gil}  {top}")
```

Each `SampleRecord` has:

- **`timestamp_us`**: Microseconds since the epoch.
- **`threads`**: A list of `ThreadSnapshot` objects, one per captured
  thread, each with thread ID, status flags (`has_gil`, `on_cpu`,
  `gil_requested`, `has_exception`, `in_gc`), and a `frames` list.

### Building a watchdog

A common use case is detecting threads that are stuck:

```python
import chronon
import time
from dataclasses import dataclass


@dataclass
class ThreadState:
    function: str
    since: float

last_state: dict[int, ThreadState] = {}
stuck_threshold = 5  # seconds

with chronon.stream_process(pid=12345, sample_interval_us=1_000_000) as records:
    for record in records:
        now = time.monotonic()
        for thread in record.threads:
            tid = thread.id
            top = thread.frames[0].function if thread.frames else "(idle)"

            if tid in last_state and last_state[tid].function == top:
                duration = now - last_state[tid].since
                if duration > stuck_threshold:
                    print(f"WARNING: Thread {tid} stuck in {top} "
                          f"for {duration:.0f}s")
            else:
                last_state[tid] = ThreadState(function=top, since=now)
```

### Single-shot sampling with `Profiler`

For maximum control over when each sample is taken, use the low-level
`Profiler` class:

```python
import chronon
import time

profiler = chronon.types.Profiler(pid=12345)

for _ in range(10):
    threads = profiler.sample()
    for t in threads:
        top = t.frames[0].function if t.frames else "(idle)"
        cpu = "CPU" if t.on_cpu else "---"
        gil = "GIL" if t.has_gil else "---"
        print(f"  thread {t.id:6d}  {cpu}  {gil}  {top}")
    print()
    time.sleep(1.0)
```

`Profiler` keeps the attachment alive between samples, so there is no
re-attach overhead per sample. Use `stream_process()` when you want
structured per-tick records with automatic lifecycle management. Use
`Profiler` when you need full control over sampling timing.

!!! tip

    You can query the target's Python version without taking a full
    sample:

    ```python
    major, minor, micro = profiler.python_version()
    print(f"Target is Python {major}.{minor}.{micro}")
    ```

See the [Reference](reference.md#chronon.types.Profiler) for the full
`Profiler` API and the [`ThreadSnapshot`](reference.md#chronon.types.ThreadSnapshot)
schema.

---

## How to check whether a process can be profiled

If your workflow discovers PIDs dynamically; from a process manager, a
container orchestrator, or a monitoring system; you should verify the
target is a supported Python process before attempting to profile it.

```python
import chronon

pid = 12345
if chronon.is_python_process(pid):
    job = chronon.profile_process(pid, "profile.bin", duration_secs=10.0)
    result = job.wait(timeout=30.0)
    print(f"Profiled {result.sample_count} samples")
else:
    print(f"PID {pid} is not a supported Python process")
```

`is_python_process()` returns `True` if the process is a CPython build
that Chronon can attach to. Specifically, it checks that the process:

1. Is alive and accessible via ptrace.
2. Has a `_PyRuntime` symbol (which all CPython 3.12+ builds do).
3. Has valid debug offsets at the `_PyRuntime` address.

The check is lightweight; no profiling happens, no threads are
suspended, no data is collected. It reads a small number of bytes from
the target's memory and returns immediately.

### Scanning for profilable processes

This is especially useful in automation scripts that iterate over many
processes:

```python
import chronon
import psutil

python_pids = []
for p in psutil.process_iter(["pid", "name"]):
    try:
        if chronon.is_python_process(p.pid):
            python_pids.append((p.pid, p.name()))
    except (psutil.NoSuchProcess, psutil.AccessDenied):
        continue

print(f"Found {len(python_pids)} profilable Python processes:")
for pid, name in python_pids:
    print(f"  PID {pid}: {name}")
```

!!! note

    `is_python_process()` returns `False` for Python processes older
    than 3.12, because they lack the debug offsets struct that Chronon
    depends on. It also returns `False` for processes you don't have
    permission to ptrace.

---

## How to integrate profiling into a CI pipeline

You can use the Python API to add automated performance profiling to
your CI/CD pipeline. This lets you catch performance regressions before
they reach production.

### Basic CI profiling script

```python
#!/usr/bin/env python3
"""Profile a benchmark and check for regressions."""
import subprocess
import sys
import time
import chronon

# 1. Launch the benchmark
proc = subprocess.Popen([sys.executable, "benchmarks/main_benchmark.py"])

# 2. Wait for initialization
for _ in range(50):
    if chronon.is_python_process(proc.pid):
        break
    time.sleep(0.1)
else:
    proc.kill()
    sys.exit("ERROR: benchmark did not start a Python process")

# 3. Profile it
job = chronon.profile_process(
    pid=proc.pid,
    output_path="ci_profile.bin",
    duration_secs=30.0,
    mode=chronon.types.SamplingMode.CpuOnly,
)
result = job.wait(timeout=60.0)
proc.wait()

if result.sample_count == 0:
    sys.exit("ERROR: collected zero samples")

# 4. Analyze
profile = chronon.read_profile("ci_profile.bin")
total = profile.sample_count or 1

# 5. Check for hot lines exceeding thresholds
from collections import Counter

line_times = Counter()
interval_us = profile.sample_interval_us
assert interval_us is not None
for sample in profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    if "main_benchmark.py" in leaf.file:
        line_times[leaf.line] += interval_us

total_us = total * interval_us
thresholds = {
    42: 30.0,  # line 42 should be < 30% of total time
    67: 10.0,  # line 67 should be < 10% of total time
}

failures = []
for line, time_us in line_times.items():
    pct = time_us / total_us * 100
    if line in thresholds and pct > thresholds[line]:
        failures.append(f"line {line}: {pct:.1f}% (threshold: {thresholds[line]}%)")

if failures:
    print("PERFORMANCE REGRESSION DETECTED:")
    for f in failures:
        print(f"  {f}")
    sys.exit(1)
else:
    print(f"All checks passed ({result.sample_count} samples, "
          f"{result.duration_secs:.1f}s)")
```

### What to check

Useful things to assert on in CI:

- **Line time thresholds**: A critical code path should not exceed
  X% of total time.
- **Runtime stats ratios**: CPU utilization should stay above a minimum
  (e.g., >70% for a compute-bound benchmark).
- **Sample count**: If the sample count drops unexpectedly, the target
  may have crashed or become unprofilable.
- **Regression vs baseline**: Compare against a saved baseline profile
  from the last known-good commit (see [How to compare two
  profiles](#how-to-compare-two-profiles-for-regression-detection)).

!!! tip

    Save the binary profile as a CI artifact so you can download and
    inspect it locally if a check fails. The binary format is compact
    and contains all the raw data; you can load it with
    `read_profile()` on your laptop and do deeper analysis.

---

## How to iterate over individual samples and frames

Sometimes you need to look at individual samples; maybe to build a
timeline, to correlate thread state with stack content, or to implement
custom aggregation logic.

### Walking samples

```python
import chronon

profile = chronon.read_profile("profile.bin")

for sample in profile:
    # Each sample is a snapshot of one thread at one point in time
    print(f"Thread {sample.thread_id} at t={sample.timestamp_us}us")
    print(f"  GIL: {sample.has_gil}  CPU: {sample.on_cpu}  "
          f"GC: {sample.in_gc}  Exception: {sample.has_exception}")
    print(f"  Stack depth: {len(sample)}")

    # Frames are innermost (leaf) first
    for i, frame in enumerate(sample):
        indent = "  " if i == 0 else "    "  # highlight the leaf
        print(f"{indent}{frame.function} @ {frame.file}:{frame.line}")
    print()
```

Iterating over a `Profile` yields `Sample` objects ordered by timestamp.
Each `Sample` has:

- **State flags**: `has_gil`, `on_cpu`, `cpu_unknown`, `gil_requested`,
  `has_exception`, `in_gc`.
- **Metadata**: `thread_id`, `timestamp_us`.
- **Stack**: iterable over `Frame` objects, innermost first.
  Also supports `len(sample)` and indexing `sample[0]`.

### Filtering samples by state

You can use the state flags to select specific subsets of samples.
State flags are populated when the profile is captured with the CLI's
`--mode all` (see [CPU-bound vs I/O-bound](#how-to-understand-whether-your-code-is-cpu-bound-or-io-bound)).

```python
# Only samples where the thread was on-CPU and holding the GIL
hot_samples = [s for s in profile if s.on_cpu and s.has_gil]
print(f"{len(hot_samples)} samples on-CPU with GIL "
      f"(out of {profile.sample_count} total)")

# Only samples during exception handling
exception_samples = [s for s in profile if s.has_exception]
print(f"{len(exception_samples)} samples during exception handling")

# Only samples from a specific thread
first_tid = next(s.thread_id for s in profile if len(s) > 0)
thread_samples = [s for s in profile if s.thread_id == first_tid]
print(f"{len(thread_samples)} samples from thread {first_tid}")
```

### Building a timeline

Because samples have timestamps, you can build time-series
visualizations:

```python
import chronon

profile = chronon.read_profile("profile.bin")
threads: dict[int, list] = {}

for sample in profile:
    tid = sample.thread_id
    if tid not in threads:
        threads[tid] = []
    top_func = list(sample)[0].function if len(sample) > 0 else "(idle)"
    threads[tid].append((sample.timestamp_us / 1000, top_func, sample.on_cpu, sample.has_gil))

# Show thread activity summary
for tid, snapshots in threads.items():
    cpu_count = sum(1 for s in snapshots if s[2])
    duration_ms = snapshots[-1][0] - snapshots[0][0]
    print(f"Thread {tid}: {len(snapshots)} samples over {duration_ms:.0f}ms, "
          f"CPU {cpu_count / len(snapshots) * 100:.0f}%")
```

---

## How to render terminal heatmaps (non-Jupyter)

If you are not in a notebook but want a visual heatmap in the terminal,
use the `render_text_heatmap` helper:

```python
import chronon
from pathlib import Path
from chronon.visualization import render_text_heatmap

source = Path("target.py").read_text(encoding="utf-8")
profile = chronon.read_profile("profile.bin")
print(render_text_heatmap(source, profile, "target.py", use_self=False))
```

This renders an ANSI-colored heatmap to stdout, suitable for terminal
workflows where you want a quick visual overview without starting a
notebook or browser.

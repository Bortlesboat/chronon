# Python API How-To Guides

Practical recipes for common profiling tasks. Each section addresses a
specific goal. Jump to whichever one matches your situation.

Unlike the [Tutorial](tutorial.md), which walks through a single
end-to-end workflow, these guides are independent. You can read them in
any order. Each one starts with the problem, shows the code, and
explains the behavior and its cause.

For the full API surface, see the [Reference](reference.md). For
background on how the API's pieces fit together, see
[Concepts](concepts.md).

---

## How to profile a process from a Python script

You want to capture an active Python process from Python code.
The API also supports a process that your script starts.

**If you already know the PID**: perhaps you found it with `ps`,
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
and output path. The default Python capture does not stop the target for
each sample. Native capture and blocking capture suspend target threads.

The binary file includes the collected stacks, selected status flags,
Python version, and sample interval. The default `SamplingMode.All` does
not collect CPU state. For CPU percentages, use a CLI `--mode all` capture
as described [below](#how-to-understand-whether-your-code-is-cpu-bound-or-io-bound).
You can copy the file to another machine for analysis with a compatible
Chronon version.

**If you start the target yourself**, launch it before attachment.
This applies to test harnesses, benchmark runners, and CI jobs:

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
default is 1000 us (1 ms), which gives 1,000 samples per second. An interval of 100 us captures finer-grained detail at the cost of more data and
slightly more overhead:

```python
job = chronon.profile_process(
    pid=proc.pid,
    output_path="profile.bin",
    duration_secs=10.0,
    sample_interval_us=100,  # 10 kHz
)
```

Shorter intervals produce larger profiles and increase profiler work.
Capture overhead also depends on the selected options and target workload.
For most workloads, start with the default 1 ms interval.
Use a shorter interval when your analysis needs finer time resolution.

!!! tip

    If `result.sample_count` is zero, make sure that the target is active and ptrace permissions permit access.
    See [Platform permissions](../guide/how-to.md#how-to-set-up-platform-permissions).
    On Linux, the Yama security module can restrict ptrace access.
    The command `echo 0 | sudo tee /proc/sys/kernel/yama/ptrace_scope` relaxes this restriction until the next boot.

---

## How to profile subinterpreters

Your target creates several Python interpreters in one process.
Capture APIs select only the main interpreter by default.
Pass `subinterpreters=True` to include the other interpreters.

Save the [subinterpreter example](../guide/how-to.md#how-to-profile-subinterpreters)
as `subinterpreter_demo.py`. Use CPython 3.14 or newer for that workload.
Run this script from the same directory.
It saves a two-second capture, then takes one live sample:

```python
import subprocess
import sys

import chronon

proc = subprocess.Popen(
    [sys.executable, "subinterpreter_demo.py"],
    stdout=subprocess.PIPE,
    text=True,
)
try:
    assert proc.stdout is not None
    if proc.stdout.readline().strip() != "Ready":
        raise RuntimeError("Target did not become ready")

    job = chronon.profile_process(
        proc.pid,
        "interpreters.bin",
        duration_secs=2.0,
        subinterpreters=True,
    )
    result = job.wait(timeout=10.0)
    print(f"Collected {result.sample_count} samples")

    profiler = chronon.types.Profiler(proc.pid, subinterpreters=True, blocking=True)
    for thread in profiler.sample():
        print(f"Thread {thread.id}, interpreter {thread.interpreter_id}")
        for frame in thread.frames:
            print(f"  {frame.function}")
finally:
    proc.wait(timeout=15.0)
    if proc.stdout is not None:
        proc.stdout.close()
```

Look for `calculate` and `<interpreter 1>` in the printed frames.
The interpreter ID can differ in your application.
`ThreadSnapshot.interpreter_id` identifies the interpreter that owns the innermost Python frames.

The live example uses blocking mode to prevent stack changes during the sample.
This briefly suspends target threads.
When one interpreter calls another on the same OS thread, Chronon combines their frames into one stack.
The combined stack counts as one sample.
Synthetic `<interpreter N>` frames identify the segments in that stack.
The saved profile also retains those boundary frames.

The option also applies to `profile_self`, `stream_process`, and `stream_self`.
For Jupyter, use `%%profile --subinterpreters`.
See [API Reference](reference.md) for the capture signatures.

---

## How to profile the current process

Use `profile_self()` as a context manager to profile the current process. This is handy for benchmarks and test harnesses:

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

On Linux, self-profiling requires `native=False` and `blocking=False`.
The kernel does not permit a process to ptrace its own threads.
Use a separate profiler process for native or blocking capture of this program.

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
writes the data collected so far. `wait()` returns the final
result. The output file is complete and loadable. It just contains
fewer samples than a full capture.

---

## How to find out why your program is slow

You have a profile. Now you want to know where the time went. Iterate
over the profile's samples to build the aggregation you need.

### Self time: finding the expensive lines

Self time counts only the **leaf frame** of each sample.
This estimates direct cost at the active frame, without its callees.
In a Python-only capture, native extension work appears at the Python caller.
Inspect lines with high self time for expensive code or extension calls.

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

    If `foo()` calls `bar()`, a sample inside `bar` contributes to both functions' cumulative time.
    Only `bar` gets self time because it is the leaf frame.
    Use cumulative time to find expensive call paths.
    Use self time to find expensive lines.

    For a deeper explanation, see [Concepts: Cumulative time vs self
    time](concepts.md#cumulative-time-vs-self-time).

### Custom aggregations

Iterate over the profile for custom thread timelines, comparisons of state flags and stacks, or other aggregations:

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

Your program is slow, but the cause can be computation, I/O, or lock waits.
CPU-bound code can need a better algorithm or a faster implementation.
I/O-bound code can need async operations, larger batches, or faster services.

!!! important "CPU percentages require an unfiltered capture with CPU state"

    Use CLI `--mode all` to retain both on-CPU and off-CPU samples with CPU state.
    The Python API's default `SamplingMode.All` maps to CLI wall mode and
    leaves `on_cpu` as `False`.
    `SamplingMode.CpuOnly` collects CPU state but retains only on-CPU samples.
    That filtered profile cannot show the fraction of time off CPU.

```bash
chronon run --mode all --format binary -o profile.bin -- python app.py
```

Read that capture from Python and count the flags:

```python
import chronon

profile = chronon.read_profile("profile.bin")  # captured with --mode all
total = profile.sample_count
if total == 0:
    raise ValueError("The profile contains no samples")

on_cpu = sum(s.on_cpu for s in profile)
gil_held = sum(1 for s in profile if s.has_gil)
in_gc = sum(1 for s in profile if s.in_gc)

cpu_pct = on_cpu / total * 100
gil_pct = gil_held / total * 100
gc_pct = in_gc / total * 100

print(f"Total samples: {total}")
print(f"On CPU:        {cpu_pct:.1f}%")
print(f"Holding GIL:   {gil_pct:.1f}%")
print(f"In GC:         {gc_pct:.1f}%")
print(f"Without CPU flag: {100 - cpu_pct:.1f}%")
```

For example, 600 on-CPU samples out of 1,000 thread samples gives 60%.
This percentage estimates the fraction of thread samples with CPU activity.
It does not measure the process's share of total machine CPU capacity.
On Linux, `on_cpu` includes runnable threads that wait on a run queue.
In CLI all-mode capture, an unreadable state leaves `on_cpu=False` without a separate `cpu_unknown` flag.
Failed state reads can therefore reduce this estimate.

Use the percentages to guide the next step:

- **High `on_cpu` (>80%)**: Most samples indicate CPU activity.
  Inspect hot loops and expensive calls in the CPU profile.

- **Low `on_cpu` (<20%)**: Most samples lack the CPU flag.
  Inspect wall stacks for I/O and lock waits, with the CPU-state limits above in mind.

- **High `gil_held` with low `on_cpu`**: This can indicate a GIL owner off CPU.
  Inspect its stacks and the `gil_requested` flags before you conclude that
  other threads wait for the GIL.

- **Non-trivial `in_gc`**: This percentage describes samples during garbage collection.
  Compare the GC activity and object allocation rate with a baseline.

To focus on code with CPU activity, use `SamplingMode.CpuOnly`:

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

Your multithreaded program does not scale with thread count.
More threads did not improve throughput, or they reduced it.
You suspect GIL contention.

### Collect a GIL-focused profile

Use `GilOnly` mode to collect samples from threads that hold the GIL:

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

Chronon records a sample only when the thread holds the GIL.
It excludes threads that sleep, block on I/O, or execute C code without the GIL.
The profile shows code with the interpreter lock held.

### Analyze the contention picture

To compare CPU and GIL activity, capture with the CLI's `--mode all`.
This records CPU and GIL state (`on_cpu`, `has_gil`, `gil_requested`) without a GIL filter:

```bash
chronon run --mode all --format binary -o profile_all.bin -p $PID
```

Then analyze the profile:

```python
profile = chronon.read_profile("profile_all.bin")  # captured with CLI --mode all
total = profile.sample_count or 1

on_cpu_with_gil = sum(s.on_cpu and s.has_gil for s in profile)
has_gil = sum(1 for s in profile if s.has_gil)
gil_requested = sum(s.gil_requested for s in profile)

print(f"Total samples:            {total}")
print(f"Holding GIL:              {has_gil / total * 100:.1f}%")
print(f"On CPU while holding GIL: {on_cpu_with_gil / total * 100:.1f}%")
print(f"GIL requested:           {gil_requested / total * 100:.1f}%")
```

Use the flag counts to choose which stacks to inspect:

- **High `on_cpu_with_gil`**: The capture contains CPU work with the GIL held.
  A high `gil_requested` percentage also indicates threads that wait for the GIL.
  Use the GIL profile to find the code that holds the lock.

- **High `has_gil` with low `on_cpu_with_gil`**: This can indicate a GIL owner off CPU.
  Inspect its stacks for waits or code that blocks without release of the GIL.

- **Low `has_gil`**: This percentage alone cannot exclude GIL contention.
  Many idle threads or threads that wait can reduce the aggregate percentage.
  Compare `gil_requested` and inspect individual threads.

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

Every sample in a `GilOnly` profile represents a thread with the GIL held.
Use line times to find the code that accounts for most of those samples.
Then optimize that code or move work to an implementation that releases the GIL.
A C extension or `concurrent.futures.ProcessPoolExecutor` can supply alternatives.

!!! tip

    For a quick GIL check, capture with CLI `--mode all` and count the `has_gil` flags.
    See [CPU-bound vs I/O-bound](#how-to-understand-whether-your-code-is-cpu-bound-or-io-bound) for the pattern.
    Use `GilOnly` to focus the analysis on GIL behavior.

---

## How to profile code that uses C extensions

When time disappears into NumPy, OpenSSL, lxml, or any other compiled
extension, a Python-only profile shows a single opaque frame at the
call site. You see that your code called `np.dot()`, but not what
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

With `native=True`, Chronon combines Python and native stacks into one call tree.
You can trace calls from Python through the interpreter and compiled extension to individual C functions.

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

Native frames typically have file paths for shared libraries
(like `/usr/lib/libpython3.12.so` or `/usr/lib/libblas.so`) while Python
frames point to `.py` files. You will see function names like
`ZSTD_compressBlock_fast`, `cblas_dgemm`, or `SSL_do_handshake`
alongside your Python code.

### When to use native profiling

Use native unwinding when:

- **Time vanishes into C extensions**: If self-time analysis shows little
  self time at a call site that you know is expensive, the time is inside
  a compiled extension.
- **You need to inspect your C extension**: See exactly which C
  functions are hot in the same profiler.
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

You want to compare profiles from before and after a code, dependency, or configuration change.
Use the results to identify faster or slower code paths.

Python status flags such as `has_gil` and `in_gc` are also available in wall mode.
For a comparison with CPU percentages, capture both profiles with CLI `--mode all`.
This example compares the recorded flag counts:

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
durations have different absolute time values, so compare their percentages instead of absolute values. A function that took 200 ms in a 2-second
profile and 400 ms in a 4-second profile is not a regression. It is
10% of total time in both cases.

!!! tip "CI integration"

    You can use this comparison pattern in CI to catch performance
    regressions automatically.
    Profile the benchmark suite before and after the change.
    Compare the results.
    Fail the build if a line exceeds its permitted threshold.
    See [How to integrate profiling into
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

The `opcodes=True` flag tells Chronon to record the bytecode opcode active in each frame at the time of sampling. This adds a small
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

Use blocking mode when failed or inconsistent samples affect your analysis.
Deep recursion, frequent coroutine switches, or heavy asyncio use can increase these failures.

### Why samples fail

In nonblocking mode (the default), Chronon reads memory while the target executes.
The target can change its stack between the frame pointer read and the frame data read.
Chronon discards a sample if it finds this inconsistency.

For most workloads this is fine. The vast majority of samples succeed,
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
    a few microseconds every millisecond. This is usually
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
[Speedscope](https://www.speedscope.app/) in your browser.

### Custom analysis on collapsed stacks

The collapsed stacks built above are also useful input for custom analysis:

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

You want periodic snapshots during a long capture.
For example, compare early and late iterations of a training loop.
A snapshot saves the current data while capture continues.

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

    `snapshot()` raises `RuntimeError` after the job completes.
    Inspect `job.done` before you request a snapshot.
    The job can still complete between that check and the snapshot call.

The CLI provides the same capability through the `--control` channel's
`snapshot` command. See
[How-To: Use the control channel](../guide/how-to.md#how-to-use-the-control-channel-for-runtime-commands).

---

## How to stream live data without saving to disk

Use a live stream for a monitoring dashboard, watchdog, or custom analysis loop.

### Basic streaming

`stream_process()` returns an iterator of `SampleRecord` objects, each with thread snapshots from one tick:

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
            gil = "GIL" if thread.has_gil else "---"
            print(f"  t={record.timestamp_us}  thread={thread.id}  "
                  f"{gil}  {top}")
```

Each `SampleRecord` has:

- **`timestamp_us`**: Microseconds since the epoch.
- **`threads`**: A list of `ThreadSnapshot` objects, one per captured
  thread, each with thread ID, status flags (`has_gil`, `on_cpu`,
  `gil_requested`, `has_exception`, `in_gc`), and a `frames` list.

### Building a watchdog

Use repeated samples to find threads that remain in the same function:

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
        gil = "GIL" if t.has_gil else "---"
        print(f"  thread {t.id:6d}  {gil}  {top}")
    print()
    time.sleep(1.0)
```

`Profiler` keeps the attachment alive between samples, so there is no
re-attach overhead per sample. Use `stream_process()` when you want
structured per-tick records with automatic lifecycle management. Use
`Profiler` when you need full control over sampling timing.

!!! tip

    You can query the target's Python version without a full sample:

    ```python
    major, minor, micro = profiler.python_version()
    print(f"Target is Python {major}.{minor}.{micro}")
    ```

See the [Reference](reference.md#chronon.types.Profiler) for the full
`Profiler` API and the [`ThreadSnapshot`](reference.md#chronon.types.ThreadSnapshot)
schema.

---

## How to check whether a process can be profiled

A process manager, container orchestrator, or monitoring system can supply PIDs to your workflow.
Before capture, make sure that the target is a supported Python process.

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

The check is lightweight. No profiling happens, no threads are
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
    except (PermissionError, psutil.NoSuchProcess, psutil.AccessDenied):
        continue

print(f"Found {len(python_pids)} profilable Python processes:")
for pid, name in python_pids:
    print(f"  PID {pid}: {name}")
```

!!! note

    `is_python_process()` returns `False` for Python processes older
    than 3.12, because they lack the debug offsets struct that Chronon
    depends on. Explicit permission-denied results raise `PermissionError`.
    The example above skips those targets.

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

- **Line time thresholds**: Set a maximum permitted percentage for a critical code path, such as
  X% of total time.
- **Runtime stats ratios**: Use a CLI `--mode all` capture for CPU percentages.
  A `CpuOnly` profile excludes off-CPU samples and cannot measure CPU utilization.
- **Sample count**: If the sample count drops unexpectedly, the target
  can be unavailable or no longer support capture.
- **Regression vs baseline**: Compare against a saved baseline profile
  from the last known-good commit (see [How to compare two
  profiles](#how-to-compare-two-profiles-for-regression-detection)).

!!! tip

    Save the binary profile as a CI artifact so you can download and
    inspect it locally if a check fails. The binary format is compact
    and contains all the raw data. You can load it with
    `read_profile()` on your laptop and do deeper analysis.

---

## How to iterate over individual samples and frames

Use individual samples for a timeline, a comparison of state flags and stacks, or custom aggregation logic.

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

Iteration over a `Profile` yields `Sample` objects ordered by timestamp.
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
workflows where you want a quick visual overview without a notebook or browser.

# Python API Tutorial

This tutorial shows how to capture and analyze a Python program from Python code.
You will load the profile and find where the target spends time.
The analysis fits in one short script.

!!! tip "Prerequisites"

    Install Chronon into the Python environment used for this tutorial.
    Use upstream CPython 3.13–3.15, or a Chronon-patched CPython 3.12 build.
    On Linux, ensure you have ptrace
    permissions. See
    [Platform permissions](../guide/how-to.md#how-to-set-up-platform-permissions).

```bash
python3 -m pip install chronon-profiler
```

For an unreleased checkout or an unavailable package, use the
[source build instructions](https://github.com/hudson-trading/chronon#build-from-source).


## Create a target program

We need something realistic to profile. Create a file called
`target.py`:

```python
# target.py
"""A small workload that mixes C extension work and pure Python."""
import time
import hashlib


def compute_hashes(n=500_000):
    """Hash strings in a loop; pure Python + C extension."""
    results = []
    for i in range(n):
        results.append(hashlib.sha256(str(i).encode()).hexdigest())
    return results


def sort_results(results):
    """Sort the hash strings; pure Python comparison."""
    return sorted(results)


def simulate_io():
    """Pretend to wait for a network response."""
    time.sleep(0.5)


def main():
    simulate_io()
    results = compute_hashes()
    sorted_results = sort_results(results)
    print(f"Processed {len(sorted_results)} items")


if __name__ == "__main__":
    main()
```

This script mixes three workload types on purpose:

- **I/O wait**: `simulate_io()` sleeps to simulate a network call.
- **C extension work**: `hashlib.sha256` does the hash computation in C.
- **Pure Python**: the `for` loop and `sorted()` run under the GIL.

Run it once to verify:

```bash
python3 target.py
```

```
Processed 500000 items
```


## Profile it from Python

Create a second file called `analyze.py`:

```python
# analyze.py
"""Profile target.py and print where time goes."""
import subprocess
import sys
import time
import chronon

# 1. Launch the target
proc = subprocess.Popen([sys.executable, "target.py"])
time.sleep(0.1)  # let the interpreter initialize

# 2. Profile it
job = chronon.profile_process(
    proc.pid,
    "profile.bin",
    duration_secs=30.0,  # stops when the process exits
    sample_interval_us=1_000,
)
result = job.wait(timeout=60.0)
proc.wait()
print(f"Collected {result.sample_count} samples in {result.duration_secs:.1f}s")
```

Run it:

```bash
python3 analyze.py
```

```
Processed 500000 items
Collected 4523 samples in 4.5s
```

`profile_process()` returns a `ProfileProcessJob` immediately.
Capture runs in a background thread.
`job.wait()` blocks until capture completes.
It returns a `ProfileRunResult` with the sample count, duration, and output path.

The default Python capture does not suspend target threads.
Native capture and blocking capture suspend target threads.
Profiler overhead depends on the options and sample interval.


## Load the profile

Add to `analyze.py`:

```python
# 3. Load and inspect
profile = chronon.read_profile("profile.bin")
interval_us = profile.sample_interval_us
assert interval_us is not None

print(f"Python version: {'.'.join(map(str, profile.python_version))}")
print(f"Samples:        {profile.sample_count}")
print(f"Interval:       {interval_us}us")
```

```
Python version: 3.13.2
Samples:        4523
Interval:       1000us
```

The `Profile` object holds every sample from the session. It knows the
target's Python version (read directly from the process's memory), the
sample interval, and is iterable over individual `Sample` objects.


## Iterate over samples and frames

The `Profile` is iterable. Each item is a `Sample`. One thread's
snapshot at one point in time. Each `Sample` is itself iterable over
`Frame` objects:

```python
# 4. Peek at the first non-empty sample
for sample in profile:
    if len(sample) == 0:
        continue
    print(f"Thread {sample.thread_id} at t={sample.timestamp_us}us")
    print(f"  GIL: {sample.has_gil}")
    print(f"  Stack ({len(sample)} frames):")
    for frame in sample:
        print(f"    {frame.function} @ {frame.file}:{frame.line}")
    break
```

```
Thread 12345 at t=1795000087102345us
  GIL: True
  Stack (3 frames):
    compute_hashes @ target.py:11
    main @ target.py:27
    <module> @ target.py:33
```

Frames are ordered innermost (leaf) first: `frames[0]` is the function
that executed at capture time. The last frame is the entry point.
Each `Sample` also carries thread state flags (`has_gil`, `on_cpu`,
`gil_requested`, `has_exception`, `in_gc`) that tell you exactly what
the thread's activity at capture time.


## Find where time goes

You can build custom aggregations when you iterate over samples. For example,
to get a runtime breakdown:

```python
# 5. Runtime breakdown for target.py
total = profile.sample_count or 1
gil_held = sum(1 for s in profile if s.has_gil)
in_gc = sum(1 for s in profile if s.in_gc)

print(f"\nRuntime breakdown ({total} samples):")
print(f"  GIL held:  {gil_held / total * 100:.0f}%")
print(f"  In GC:     {in_gc / total * 100:.0f}%")
```

```
Runtime breakdown (4523 samples):
  GIL held:  78%
  In GC:     0%
```

The example reports the GIL as held in 78% of samples. This percentage
does not measure CPU use. The default `SamplingMode.All` collects wall-clock
samples without CPU state, so `on_cpu` remains `False`.
Sample counts and percentages depend on your machine.

Now look at where time is spent line by line:

```python
# 6. Hottest lines by self time
from collections import Counter

line_times = Counter()
interval_us = profile.sample_interval_us
assert interval_us is not None
for sample in profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    if "target.py" in leaf.file:
        line_times[leaf.line] += interval_us

print("\nHottest lines (self time):")
total_us = interval_us * total
for line, time_us in line_times.most_common(5):
    pct = time_us / total_us * 100
    print(f"  line {line:3d}: {time_us / 1000:7.1f}ms  ({pct:.1f}%)")
```

```
Hottest lines (self time):
  line  11:    1923.0ms  (42.5%)
  line  17:    1412.0ms  (31.2%)
  line  22:     502.0ms  (11.1%)
  line  10:     412.0ms  ( 9.1%)
  line  12:     211.0ms  ( 4.7%)
```

Line 11 is the `hashlib.sha256(...)` call. Line 17 is `sorted()`. These
are your optimization targets.


## Collect CPU state

The default capture above shows wall-clock stacks and GIL state.
For a CPU percentage, add this step to `analyze.py`.
It runs the same target through CLI `--mode all`, then reads the capture from Python:

```python
# 7. Capture CPU state
subprocess.run(
    [
        "chronon", "run", "--mode", "all", "--format", "binary",
        "-o", "state.bin", "--", sys.executable, "target.py",
    ],
    check=True,
)
state_profile = chronon.read_profile("state.bin")
if state_profile.sample_count:
    on_cpu = sum(s.on_cpu for s in state_profile)
    print(f"On CPU: {on_cpu / state_profile.sample_count * 100:.0f}% of samples")
else:
    print("No samples collected")
```

`SamplingMode.CpuOnly` also collects CPU state, but retains only on-CPU samples.
That filtered profile cannot show the fraction of elapsed time on CPU.
In CLI all-mode capture, an unreadable CPU state leaves `on_cpu=False`
without a separate `cpu_unknown` flag. The percentage is therefore an estimate.
See [CPU and I/O analysis](how-to.md#how-to-understand-whether-your-code-is-cpu-bound-or-io-bound)
for a complete interpretation.


## Stream live data (no file needed)

Use `stream_process()` to inspect a process in real time without a file.
It yields one `SampleRecord` per capture tick:

```python
# 8. Live streaming
proc = subprocess.Popen([sys.executable, "target.py"])
time.sleep(0.1)

with chronon.stream_process(
    proc.pid,
    sample_interval_us=5_000,
    duration_secs=1.0,
) as records:
    for record in records:
        for thread in record.threads:
            top = thread.frames[0].function if thread.frames else "(idle)"
            gil = "GIL" if thread.has_gil else "---"
            print(f"  t={record.timestamp_us}  thread={thread.id}  "
                  f"{gil}  {top}")

proc.wait()
```

Each `SampleRecord` contains a `timestamp_us` and a list of
`ThreadSnapshot` objects with full thread state flags and call stacks.
The stream ends when the duration expires or the target exits.


## What's next

That is the core workflow: launch, profile, load, analyze. From here:

- **[How-To Guides](how-to.md)**: recipes for specific tasks:
  session snapshots, GIL analysis, profile comparisons, stack export, live samples, native capture, and CI integration.
- **[API Reference](reference.md)**: every class, method, and type
  in the `chronon` package.
- **[Concepts](concepts.md)**: how the API is designed, cumulative
  vs self time, sampling modes, the binary format.
- **[Jupyter Integration](jupyter.md)**: profile notebook cells
  with `%%profile` and view inline heatmaps.
- **[Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)**: when to use
  wall, CPU, GIL, and exception modes.

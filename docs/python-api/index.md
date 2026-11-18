# Python API

Chronon's Python package lets you capture and analyze profiles from Python code.
Your scripts can attach to processes, collect samples, load profiles, and query time estimates.
Use the API in scripts, test harnesses, CI jobs, or Jupyter notebooks.

```python
import chronon
```

Capture functions are available through `chronon`.
Classes and enumerations are available through `chronon.types`.
For example, use `chronon.types.Profiler` for live samples.


## Why use the Python API instead of the CLI?

The CLI is the fastest path from "I wonder what is slow" to a flamegraph.
The Python API is for situations where you need more control:

- **Automated workflows**: profiling a subprocess in a test suite,
  CI pipeline, or benchmark harness where you want to collect, analyze,
  and assert on results without shell commands.
- **Custom analysis**: the CLI produces flamegraphs and exports. The
  Python API gives you raw per-sample, per-line, and per-opcode timing
  data so you can build your own reports, comparisons, or regressions.
- **Live monitoring**: `stream_process()` and `Profiler` let you
  observe thread state in real time, build watchdogs, or integrate
  profiling into custom dashboards.
- **Notebook integration**: profile a cell and see an inline heatmap
  inside Jupyter.


## The three layers of the API

The Python API has three distinct layers that match three different
profiling workflows.

### Batch: profile now, analyze later

```python
import chronon

# Attach, sample for 10 seconds, write a binary file
job = chronon.profile_process(
    pid=12345,
    output_path="profile.bin",
    duration_secs=10.0,
    mode=chronon.types.SamplingMode.CpuOnly,
)
result = job.wait(timeout=30.0)

# Load the file and iterate over samples
profile = chronon.read_profile("profile.bin")
from collections import Counter
line_times = Counter()
interval_us = profile.sample_interval_us
assert interval_us is not None
for sample in profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    if "my_module.py" in leaf.file:
        line_times[leaf.line] += interval_us

for line, time_us in line_times.most_common(5):
    print(f"  line {line}: {time_us / 1000:.1f}ms self")
```

`profile_process()` launches a background sampling thread and returns a
`ProfileProcessJob` immediately. Call `wait()` to block until sampling
finishes. `read_profile()` loads the binary file into a `Profile` object
that you can iterate over to build custom aggregations. For long-running
sessions, call `job.snapshot()` to capture point-in-time checkpoints
while capture continues.

This is the workflow for performance investigations: collect a complete
profile, then slice it any way you want.

### Streaming: observe threads in real time

```python
import chronon

with chronon.stream_process(pid=12345, duration_secs=5.0) as records:
    for record in records:
        for thread in record.threads:
            top = thread.frames[0].function if thread.frames else "(idle)"
            print(f"Thread {thread.id}: {top}")
```

`stream_process()` yields `SampleRecord` objects as they are collected.
Each record contains one tick's worth of thread snapshots with status
flags and call stacks. The selected mode determines which flags Chronon collects.
Use this for monitoring dashboards, watchdogs,
and real-time diagnostics.

### Live: single-shot sampling

```python
import chronon

profiler = chronon.types.Profiler(pid=12345)
threads = profiler.sample()

for thread in threads:
    top = thread.frames[0].function if thread.frames else "(idle)"
    print(f"Thread {thread.id}: {top}")
```

`Profiler` attaches once and stays attached. Each call to `sample()`
takes a single snapshot and returns a list of `ThreadSnapshot` objects.
There is no file, no loop, no duration. You control the sampling
cadence and do whatever you want with each snapshot.

For a deeper discussion of how these layers relate and when to choose
each one, see [Concepts](concepts.md).


## What's in this section

This section follows the [Diataxis](https://diataxis.fr/) framework.
Each page has a different purpose:

- **[Tutorial](tutorial.md)**: A hands-on, start-to-finish walkthrough.
  You will profile a real program, load the results, drill into samples
  and frames, find where time goes, check runtime statistics, and stream
  live data. Start here if you are new to the Python API.

- **[How-To Guides](how-to.md)**: Task-oriented recipes. Each one
  addresses a specific goal, such as subprocess capture, session snapshots, slow lines, or GIL contention.
  Other recipes cover profile comparisons, stack export, live data, and CI integration.
  Select the recipe that matches your task.

- **[Concepts](concepts.md)**: Explanations of the API layers, samples, frames, and cumulative and self time.
  This page also explains capture modes, the binary format, native stacks, and the relationship between the API and CLI.

- **[API Reference](reference.md)**: Complete reference for every public
  class, function, enum, and type in `chronon`. Includes signatures,
  parameter tables, return types, and descriptions. Covers
  `profile_process`, `stream_process`, `Profiler`, `Profile`, and all
  data types.

- **[Jupyter Integration](jupyter.md)**: How to use the `%%profile`
  cell magic to profile notebook cells and view interactive heatmap
  visualizations inline.

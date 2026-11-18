# Python API Reference

Capture functions are available from the top-level `chronon` package.
Classes and enumerations are available through `chronon.types`.

```python
import chronon
```

This page documents every class, function, enum, and type in the
package. For conceptual background on how the pieces fit together, see
[Concepts](concepts.md). For a step-by-step introduction, see the
[Tutorial](tutorial.md). For task-oriented recipes, see the
[How-To Guides](how-to.md).

---

Capture APIs default to the main interpreter. Pass `subinterpreters=True` to
`profile_process`, `profile_self`, `stream_process`, `stream_self`, or
`types.Profiler` to include all interpreters. A nested interpreter call chain on
one OS thread produces one sample, with `<interpreter N>` boundary frames. The
option is also available as `%%profile --subinterpreters` in Jupyter.
See [How to profile subinterpreters](how-to.md#how-to-profile-subinterpreters)
for a complete example.

## Module overview

| Symbol | Kind | Summary |
|--------|------|---------|
| [`profile_process()`](#chronon.profile_process) | function | Profile an active process in the background and save results to a binary file. |
| [`profile_self()`](#chronon.profile_self) | function | Context manager that profiles the current process. |
| [`stream_process()`](#chronon.stream_process) | function | Stream live sampling data from an active process. |
| [`stream_self()`](#chronon.stream_self) | function | Stream live sampling data from the current process. |
| [`read_profile()`](#chronon.read_profile) | function | Load a binary profile into a `Profile` object. |
| [`open()`](#chronon.open) | function | Alias for `read_profile()`. |
| [`is_python_process()`](#chronon.is_python_process) | function | Check whether a PID is a profilable Python process. |
| [`SamplingMode`](#chronon.types.SamplingMode) | enum | Controls which samples to keep (all, CPU-only, GIL-only, exception). |
| [`JobState`](#chronon.types.JobState) | enum | States of a background profiling job. |
| [`ProfileProcessJob`](#chronon.types.ProfileProcessJob) | class | Handle for a background profiling job. Supports mid-session snapshots via [`snapshot()`](#chronon.types.ProfileProcessJob.snapshot). |
| [`ProfileRunResult`](#chronon.types.ProfileRunResult) | class | Result of a completed profiling job. |
| [`ProcessRecordStream`](#chronon.types.ProcessRecordStream) | class | Iterator over live sampling records. |
| [`SampleRecord`](#chronon.types.SampleRecord) | class | One sampling tick from a stream. |
| [`Profile`](#chronon.types.Profile) | class | A loaded profile, iterable over `Sample` objects. |
| [`Sample`](#chronon.types.Sample) | class | One per-thread snapshot from a recorded profile. |
| [`SampleIter`](#chronon.types.SampleIter) | class | Iterator over `Sample` objects, yielded by `Profile.__iter__`. |
| [`Frame`](#chronon.types.Frame) | class | One stack frame within a recorded sample. |
| [`FrameIter`](#chronon.types.FrameIter) | class | Iterator over `Frame` objects, yielded by `Sample.__iter__`. |
| [`Profiler`](#chronon.types.Profiler) | class | Live profiler for on-demand single-shot sampling. |
| [`ThreadSnapshot`](#chronon.types.ThreadSnapshot) | class | Thread snapshot from live/streaming sampling. |
| [`FrameSnapshot`](#chronon.types.FrameSnapshot) | class | Stack frame within a `ThreadSnapshot`. |
| [`HeatmapData`](#chronon.types.HeatmapData) | class | Aggregated analysis data for visualization. |
| [`RuntimeStats`](#chronon.types.RuntimeStats) | class | Aggregate runtime statistics. |
| [`CollapsedStack`](#chronon.types.CollapsedStack) | class | One collapsed stack entry with count. |
| [`LineOpcodeStat`](#chronon.types.LineOpcodeStat) | class | Per-line/per-opcode aggregate from opcode analysis. |
| [`OpcodePosition`](#chronon.types.OpcodePosition) | class | Column-span aggregate within a `LineOpcodeStat`. |
| [`load_ipython_extension()`](#chronon.load_ipython_extension) | function | Register the `%%profile` Jupyter magic. |

---

## Functions

### `chronon.profile_process` {#chronon.profile_process}

```python
chronon.profile_process(
    pid: int,
    output_path: str | PathLike[str],
    duration_secs: float | None = 5.0,
    sample_interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    compression: bool = True,
    subinterpreters: bool = False,
) -> ProfileProcessJob
```

Profile an active Python process in the background and save results to a
binary file.

This is the primary entry point for batch profiling.
It starts a background thread that attaches to the target process and collects samples.
The job writes those samples to a compact binary file.
The optional duration limits capture time.
The call returns immediately with a
[`ProfileProcessJob`](#chronon.types.ProfileProcessJob) that you can poll,
cancel, or wait on.

The default Python capture does not suspend target threads.
With `native=True` or `blocking=True`, capture suspends target threads.
Profiler overhead depends on the capture options and sample interval.
The binary file retains the collected stacks, selected status flags, and
metadata such as the target's Python version.
Load it later with [`read_profile()`](#chronon.read_profile) for analysis.

```python
job = chronon.profile_process(
    pid=12345,
    output_path="profile.bin",
    duration_secs=10.0,
    mode=chronon.types.SamplingMode.CpuOnly,
)
result = job.wait(timeout=30.0)
print(f"Collected {result.sample_count} samples")
```

#### Parameters

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `pid` | `int` | *required* | Process ID of the target Python process. |
| `output_path` | `str \| PathLike[str]` | *required* | Destination for the binary profile file. Parent directories must exist. |
| `duration_secs` | `float \| None` | `5.0` | Maximum profiling duration in seconds. `None` means profile until cancelled or the target exits. |
| `sample_interval_us` | `int` | `1000` | Interval between samples in microseconds. The default 1000 us gives 1 kHz (1000 samples/sec). Lower values capture finer detail at the cost of larger files. |
| `mode` | [`SamplingMode`](#chronon.types.SamplingMode) | `SamplingMode.All` | Which samples to keep. `All` keeps every sample (wall-clock). `CpuOnly` discards idle samples. `GilOnly` keeps only GIL-holding samples. `Exception` keeps only exception-handling samples. |
| `native` | `bool` | `False` | When `True`, capture C/C++/Rust stack frames in addition to Python frames. Produces hybrid stacks. Higher overhead. See [Native Profiling](../guide/concepts.md#native-stack-unwinding). |
| `blocking` | `bool` | `False` | When `True`, briefly suspend target threads during each sample for atomic snapshots. Reduces failed samples at the cost of small perturbation. See [Blocking vs Non-blocking](../internals/blocking-mode.md). |
| `subinterpreters` | `bool` | `False` | Include all Python interpreters. By default, capture only the main interpreter. |
| `compression` | `bool` | `True` | Compress binary sample data with zstd. Set to `False` to write an uncompressed profile. |
| `opcodes` | `bool` | `False` | When `True`, record the bytecode opcode executing in each frame. Enables opcode-level analysis via per-frame `Frame.opcode`. |

**Returns:** [`ProfileProcessJob`](#chronon.types.ProfileProcessJob), a handle
for the background profiling job.

**Raises:**

- `ValueError` if the PID, duration, or sample interval is invalid.
- `PermissionError` if the OS denies access to the target.
- `RuntimeError` if the process does not exist, lacks supported
  Python runtime data, or Chronon cannot attach.
- `IOError` if Chronon cannot write the output file.

Errors from the background capture can also propagate from `job.wait()`.

---

### `chronon.profile_self` {#chronon.profile_self}

```python
chronon.profile_self(
    output: str | PathLike[str],
    *,
    interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    subinterpreters: bool = False,
    compression: bool = True,
    duration_secs: float | None = None,
) -> context manager[ProfileProcessJob]
```

Context manager that profiles the current process. It starts the job on
entry, then cancels and waits for it on exit. An optional duration remains
a hard upper bound if the context stays open longer.

On Linux, keep `native=False` and `blocking=False` for self-profiling.
Linux does not permit a process to ptrace its own threads.
For those capture modes, use a separate profiler process.

```python
session = chronon.profile_self("output.bin")
with session as job:
    # your workload runs here
    pass
# output.bin is now ready to read
print(f"Collected {session.result.sample_count} samples")
```

The context variable is the underlying
[`ProfileProcessJob`](#chronon.types.ProfileProcessJob), which you can poll or
inspect during execution. On exit, the job is cancelled and waited on
automatically. The context manager's `result` property contains the completed
[`ProfileRunResult`](#chronon.types.ProfileRunResult) after exit.

#### Parameters

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `output` | `str \| PathLike[str]` | *required* | Path for the binary profile file. |
| `interval_us` | `int` | `1000` | Sample interval in microseconds. |
| `mode` | [`SamplingMode`](#chronon.types.SamplingMode) | `SamplingMode.All` | Sampling mode. |
| `native` | `bool` | `False` | Enable native stack unwinding. |
| `blocking` | `bool` | `False` | Use blocking mode. |
| `subinterpreters` | `bool` | `False` | Include all Python interpreters. By default, capture only the main interpreter. |
| `opcodes` | `bool` | `False` | Capture bytecode opcodes. |
| `compression` | `bool` | `True` | Compress binary sample data with zstd. |
| `duration_secs` | `float \| None` | `None` | Maximum profiling duration. `None` means profile until the context exits. |

---

### `chronon.stream_process` {#chronon.stream_process}

```python
chronon.stream_process(
    pid: int,
    sample_interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    duration_secs: float | None = None,
    subinterpreters: bool = False,
) -> ProcessRecordStream
```

Stream live sampling data from an active process.

Returns a [`ProcessRecordStream`](#chronon.types.ProcessRecordStream) that
yields [`SampleRecord`](#chronon.types.SampleRecord) objects as they are
collected. Each record contains one tick's worth of thread snapshots.
The stream ends when the duration expires (if set), the target exits,
or you call `close()`.

Use as a context manager for automatic cleanup:

```python
with chronon.stream_process(pid=12345, duration_secs=5.0) as records:
    for record in records:
        for thread in record.threads:
            top = thread.frames[0].function if thread.frames else "(idle)"
            print(f"t={record.timestamp_us}  {thread.id}  {top}")
```

#### Parameters

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `pid` | `int` | *required* | Process ID of the target Python process. |
| `sample_interval_us` | `int` | `1000` | Interval between samples in microseconds. |
| `mode` | [`SamplingMode`](#chronon.types.SamplingMode) | `SamplingMode.All` | Sampling mode. |
| `native` | `bool` | `False` | Enable native stack unwinding. |
| `blocking` | `bool` | `False` | Use blocking mode. |
| `subinterpreters` | `bool` | `False` | Include all Python interpreters. By default, capture only the main interpreter. |
| `opcodes` | `bool` | `False` | Capture bytecode opcodes. |
| `duration_secs` | `float \| None` | `None` | Maximum streaming duration. `None` means stream until the target exits or `close()` is called. |

**Returns:** [`ProcessRecordStream`](#chronon.types.ProcessRecordStream)

**Raises:**

- `ValueError` if the PID, duration, or sample interval is invalid.
- `PermissionError` if the OS denies access to the target.
- `RuntimeError` if attachment or sampling fails.

Capture errors can propagate during iteration of the stream.

---

### `chronon.stream_self` {#chronon.stream_self}

```python
chronon.stream_self(
    *,
    interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    subinterpreters: bool = False,
    duration_secs: float | None = None,
) -> ProcessRecordStream
```

Stream live sampling data from the current process. Convenience wrapper
that calls `stream_process(os.getpid(), ...)`.

On Linux, keep `native=False` and `blocking=False`.
For native or blocking capture, use `stream_process` from another process.

#### Parameters

Same as [`stream_process()`](#chronon.stream_process) except `pid` is
automatically set to `os.getpid()` and `interval_us` is used instead of
`sample_interval_us`.

---

### `chronon.read_profile` {#chronon.read_profile}

The current reader accepts only binary format v5. For older captures, use
the Chronon version that created the file to export a viewable format.
See [Binary format compatibility](../guide/how-to.md#binary-format-compatibility).

```python
chronon.read_profile(path: str | PathLike[str]) -> Profile
```

Load a binary profile from disk into a [`Profile`](#chronon.types.Profile)
object.

Create the file with [`profile_process()`](#chronon.profile_process)
or CLI `chronon run --format binary`.
The returned `Profile` contains all collected samples.
Iterate over the profile to read individual [`Sample`](#chronon.types.Sample) objects.

```python
profile = chronon.read_profile("profile.bin")
interval = profile.sample_interval_us
interval_label = f"{interval}us" if interval is not None else "unspecified"
print(f"{profile.sample_count} samples at {interval_label} interval")
```

#### Parameters

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `path` | `str \| PathLike[str]` | *required* | Path to the binary profile file. |

**Returns:** [`Profile`](#chronon.types.Profile), the loaded profile.

**Raises:** `IOError` if the file does not exist, is not readable, or
is not a valid Chronon binary profile.

---

### `chronon.open` {#chronon.open}

```python
chronon.open(path: str | PathLike[str]) -> Profile
```

Alias for [`read_profile()`](#chronon.read_profile).

---

### `chronon.is_python_process` {#chronon.is_python_process}

```python
chronon.is_python_process(pid: int) -> bool
```

Check whether a process is a profilable Python interpreter.

This is a lightweight, non-intrusive check. It reads a small number of
bytes from the target's memory to verify:

1. The process is alive and accessible via ptrace.
2. It has a `_PyRuntime` symbol (present in all CPython 3.12+ builds).
3. Valid debug offsets exist at the `_PyRuntime` address.

The probe reads process information without thread suspension or sample collection.
Use it before [`profile_process()`](#chronon.profile_process) when your workflow discovers PIDs dynamically.
It identifies targets that cannot supply a supported Python runtime.

```python
if chronon.is_python_process(proc.pid):
    job = chronon.profile_process(proc.pid, "profile.bin", duration_secs=5.0)
```

#### Parameters

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `pid` | `int` | *required* | OS process ID to check. |

**Returns:** `bool`. `True` means that Chronon can attach to a supported CPython build.
Supported builds include upstream 3.13–3.15 and Chronon-patched 3.12.
The function returns `False` for an unsupported target or most discovery failures.
An explicit permission-denied result instead raises `PermissionError`.
The check does not guarantee that later attachment will succeed.

**Raises:**

- `ValueError` if the PID is not positive.
- `PermissionError` if the OS denies the probe access to process information.

---

### `chronon.load_ipython_extension` {#chronon.load_ipython_extension}

```python
chronon.load_ipython_extension(ipython) -> None
```

Register the `%%profile` cell magic in an IPython or Jupyter session.

You do not normally call this function directly. Instead, run
`%load_ext chronon` in a notebook cell, which calls this function
automatically. Once loaded, the `%%profile` magic is available for
inline profiling and heatmap visualization.

See [Jupyter Integration](jupyter.md) for full details.

### `chronon.unload_ipython_extension` {#chronon.unload_ipython_extension}

```python
chronon.unload_ipython_extension(ipython) -> None
```

Unregister the `%%profile` cell magic.

---

## Enumerations

### `chronon.types.SamplingMode` {#chronon.types.SamplingMode}

```python
class chronon.types.SamplingMode(IntEnum)
```

Controls which samples are kept during profiling. Each mode filters
samples based on the thread's runtime state at the moment of capture.
Pass a mode to [`profile_process()`](#chronon.profile_process),
[`stream_process()`](#chronon.stream_process), or
[`Profiler()`](#chronon.types.Profiler) to control what data you collect.

| Value | Member | Description |
|------:|--------|-------------|
| `0` | `SamplingMode.All` | Keep every sample regardless of thread state. This is wall-clock profiling: it includes compute time, I/O waits, sleeps, GIL contention, and everything else. |
| `1` | `SamplingMode.CpuOnly` | Keep samples with `on_cpu=True`. Exclude threads that sleep or block. Linux also includes runnable threads that wait on a run queue. |
| `2` | `SamplingMode.GilOnly` | Keep only samples where the thread held the GIL. Shows which code monopolizes the interpreter lock. Essential for diagnosing GIL contention in multithreaded programs. |
| `3` | `SamplingMode.Exception` | Keep samples with an active exception. Requires Python 3.15. Useful for finding code that uses exceptions for control flow (iterators, validation patterns). |

`SamplingMode.All` maps to CLI `--mode wall`, without CPU-state lookup.
For CPU percentages across wall-clock samples, capture with CLI `--mode all`.
`SamplingMode.CpuOnly` retains only on-CPU samples and cannot measure the fraction of time off CPU.

Since `SamplingMode` is an `IntEnum`, members compare equal to their
integer values. You can use them where an API expects an `int`:

```python
assert chronon.types.SamplingMode.CpuOnly == 1
```

See [Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state) for detailed guidance
on when to use each mode, with side-by-side flamegraph comparisons.
See [Concepts: Sampling modes](concepts.md#sampling-modes-and-what-they-filter)
for how filtering works internally.

---

### `chronon.types.JobState` {#chronon.types.JobState}

```python
class chronon.types.JobState(IntEnum)
```

States of a background profiling job, returned by
[`ProfileProcessJob.poll()`](#chronon.types.ProfileProcessJob).

| Value | Member | Description |
|------:|--------|-------------|
| `0` | `JobState.Pending` | The job exists. Capture is not yet active. |
| `1` | `JobState.Running` | The sampling loop is actively collecting data. |
| `2` | `JobState.Done` | Sampling completed successfully. The output file is ready. |
| `3` | `JobState.Failed` | Sampling failed (target died, permission error, etc.). |
| `4` | `JobState.Cancelled` | The job was cancelled via `cancel()`. Output can contain partial data. |

---

## Classes

### `chronon.types.ProfileProcessJob` {#chronon.types.ProfileProcessJob}

```python
class chronon.types.ProfileProcessJob
```

Handle for a background profiling job, returned by
[`profile_process()`](#chronon.profile_process).

The sampling runs in a background thread. Use `poll()` to check
progress, `cancel()` to stop early, or `wait()` to block until
completion.

```python
job = chronon.profile_process(
    pid=12345,
    output_path="out.bin",
    duration_secs=10.0,
)
print(f"State: {job.poll()}")   # JobState.Running
result = job.wait(timeout=30.0)  # blocks until done
print(f"Collected {result.sample_count} samples")
```

#### Properties

| Property | Type | Description |
|----------|------|-------------|
| `pid` | `int` | Process ID being profiled. |
| `output_path` | `Path` | Output file path. |
| `done` | `bool` | `True` after success, failure, or cancellation. |

#### `ProfileProcessJob.poll` {#chronon.types.ProfileProcessJob.poll}

```python
ProfileProcessJob.poll() -> JobState
```

Check the current state of the job without blocking.

**Returns:** [`JobState`](#chronon.types.JobState)

#### `ProfileProcessJob.cancel` {#chronon.types.ProfileProcessJob.cancel}

```python
ProfileProcessJob.cancel() -> None
```

Request early termination. The profiler stops sampling and writes
the data collected so far. The output file is valid and
loadable after cancellation.

#### `ProfileProcessJob.snapshot` {#chronon.types.ProfileProcessJob.snapshot}

```python
ProfileProcessJob.snapshot(output: str | PathLike[str] | None = None) -> Path
```

Capture a point-in-time snapshot of the profile data collected so far
and write it to disk. Profiling continues after the snapshot is written.

This is the programmatic equivalent of the CLI's `--control` channel
`snapshot` command. It lets you capture periodic checkpoints from a
long capture session while capture continues.

The call blocks until Chronon completes the snapshot file.
It releases the GIL during the wait so that other Python threads can execute.
The call raises `RuntimeError` if the job is already complete.

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `output` | `str \| PathLike[str] \| None` | `None` | Path for the snapshot file. If `None`, a sequenced filename is generated automatically from the job's output path (e.g., `profile.001.bin`, `profile.002.bin`). |

**Returns:** `Path`, the path to the snapshot file.

**Raises:** `RuntimeError` if the profiling job is already complete
or failed.

```python
job = chronon.profile_process(pid=12345, output_path="profile.bin", duration_secs=30.0)

import time
time.sleep(5.0)
snap1 = job.snapshot()            # => profile.001.bin
time.sleep(5.0)
snap2 = job.snapshot()            # => profile.002.bin
snap3 = job.snapshot("check.bin") # => check.bin

# Each snapshot is a valid profile
profile = chronon.read_profile(snap1)
print(f"Snapshot has {profile.sample_count} samples")
```

See [How-To: Take snapshots during profiling](how-to.md#how-to-take-snapshots-during-profiling)
for practical recipes.

---

#### `ProfileProcessJob.wait` {#chronon.types.ProfileProcessJob.wait}

```python
ProfileProcessJob.wait(timeout: float | None = None) -> ProfileRunResult
```

Block until the job finishes and return the result.

After `wait()` returns, the output file is guaranteed to be complete and
safe to read with [`read_profile()`](#chronon.read_profile).

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `timeout` | `float \| None` | `None` | Maximum time to wait in seconds. `None` waits indefinitely. |

**Returns:** [`ProfileRunResult`](#chronon.types.ProfileRunResult)

**Raises:** `TimeoutError` if the timeout expires before the job
finishes.

---

### `chronon.types.ProfileRunResult` {#chronon.types.ProfileRunResult}

```python
class chronon.types.ProfileRunResult
```

Result of a completed profiling job, returned by
[`ProfileProcessJob.wait()`](#chronon.types.ProfileProcessJob.wait).

#### Properties

| Property | Type | Description |
|----------|------|-------------|
| `pid` | `int` | Process ID that was profiled. |
| `output_path` | `Path` | Path to the binary profile file. |
| `sample_count` | `int` | Total number of per-thread sample records written. Each tick contributes one record per captured thread. The thread count can change between ticks. |
| `duration_secs` | `float` | Actual profiling duration in seconds. |

---

### `chronon.types.ProcessRecordStream` {#chronon.types.ProcessRecordStream}

```python
class chronon.types.ProcessRecordStream(Iterator[SampleRecord])
```

Iterator over live sampling records, returned by
[`stream_process()`](#chronon.stream_process). Also usable as a context
manager for automatic cleanup.

```python
with chronon.stream_process(pid=12345, duration_secs=5.0) as records:
    for record in records:
        print(record.timestamp_us, len(record.threads))
```

#### Methods

| Method | Description |
|--------|-------------|
| `__iter__()` | Returns self. |
| `__next__()` | Yields the next [`SampleRecord`](#chronon.types.SampleRecord). Raises `StopIteration` when the stream ends. |
| `__enter__()` | Returns self (context manager entry). |
| `__exit__(...)` | Calls `close()` (context manager exit). |
| `close()` | Stop streaming and release resources. |

---

### `chronon.types.SampleRecord` {#chronon.types.SampleRecord}

```python
class chronon.types.SampleRecord
```

One sampling tick from a stream, with snapshots of all captured
threads at that instant.

#### Properties

| Property | Type | Description |
|----------|------|-------------|
| `timestamp_us` | `int` | Timestamp of this tick in microseconds since the epoch. |
| `threads` | `list[`[`ThreadSnapshot`](#chronon.types.ThreadSnapshot)`]` | Thread snapshots captured during this tick, one per thread. |

---

### `chronon.types.Profile` {#chronon.types.Profile}

```python
class chronon.types.Profile
```

A complete profile loaded from a binary file. Returned by
[`read_profile()`](#chronon.read_profile).

This is the main analysis object. It holds all samples collected during a
profiling session. You never construct a `Profile` directly. You always
get one from `read_profile()`.

`Profile` is iterable: each item is a [`Sample`](#chronon.types.Sample)
(one per-thread snapshot at one timestamp). It also supports `len()`.

```python
profile = chronon.read_profile("profile.bin")
print(f"Python {'.'.join(map(str, profile.python_version))}")
interval = profile.sample_interval_us
interval_label = f"{interval}us" if interval is not None else "unspecified"
print(f"{profile.sample_count} samples at {interval_label} interval")

for sample in profile:
    if len(sample) > 0:
        print(f"Thread {sample.thread_id}: {sample[0].function}")
        break
```

#### Properties

| Property | Type | Description |
|----------|------|-------------|
| `python_version` | `tuple[int, int, int]` | Python version of the profiled process, as `(major, minor, micro)`. |
| `start_timestamp_us` | `int` | Unix timestamp in microseconds when profiling started. |
| `sample_interval_us` | `int \| None` | Configured interval between samples, in microseconds, or `None` when the profile does not specify one. Profiles recorded by `profile_process()` always specify an interval. |
| `sample_count` | `int` | Total number of per-thread sample records. Each tick contributes one record per captured thread. The thread count can change between ticks. |
| `profiler_version` | `str \| None` | Version of Chronon that captured the profile, or `None` if not recorded (e.g. an older profile). For a merge, `None` unless every input agrees on one version. |
| `host` | `str \| None` | Capture host of the first recorded process, when available. |
| `user` | `str \| None` | Owner of the first recorded (target) process, when available. |
| `command_line` | `str \| None` | Command line of the first recorded process, when available. |
| `labels` | `dict[str, str]` | Labels of the first recorded process (from `--label` / `--label-from-env`), empty when none were set. |
| `processes` | `list[dict[str, object]]` | Per-process capture context: each dict has `pid`, `host`, `user`, `command_line`, `name`, and `labels`. A merged profile lists one entry per source process. |

`len(profile)` returns `sample_count`. `repr(profile)` returns a
human-readable summary string.

The capture-metadata properties describe *where and how* the profile was
recorded. `host`/`user`/`command_line`/`labels` are conveniences for the first
process. Read `processes` to see every process in a merged profile.

```python
profile = chronon.read_profile("rank0.chronon")
print(f"captured on {profile.host} as {profile.user}")
print(f"command: {profile.command_line}")
print(f"labels: {profile.labels}")            # e.g. {'rank': '0'}
for proc in profile.processes:
    print(proc["pid"], proc["name"], proc["labels"])
```

#### `Profile.__iter__` {#chronon.types.Profile.__iter__}

```python
Profile.__iter__() -> SampleIter
```

Iterate over all samples, ordered by timestamp. Each item is a
[`Sample`](#chronon.types.Sample). A snapshot of one thread at one point
in time.

```python
for sample in profile:
    top = sample[0].function if len(sample) > 0 else "(idle)"
    print(f"t={sample.timestamp_us}us  thread={sample.thread_id}  {top}")
```

#### `Profile.has_opcodes` {#chronon.types.Profile.has_opcodes}

```python
Profile.has_opcodes() -> bool
```

Check whether this profile contains opcode-level data.

Returns `True` if the profile was captured with `opcodes=True`, `False`
otherwise. Check this before you inspect `Frame.opcode`.

---

### `chronon.types.Sample` {#chronon.types.Sample}

```python
class chronon.types.Sample
```

A single profiling sample from a recorded profile. Each sample captures
the state of one thread at one point in time: its identity, status flags, and call stack.

You get samples when you iterate over a [`Profile`](#chronon.types.Profile).

#### Properties

| Property | Type | Description |
|----------|------|-------------|
| `thread_id` | `int` | OS thread ID that was sampled. |
| `process_id` | `int` | OS process ID that was sampled. |
| `timestamp_us` | `int` | Unix timestamp in microseconds. Subtract `profile.start_timestamp_us` for time relative to capture start. |
| `has_gil` | `bool` | Thread held the GIL when sampled. |
| `on_cpu` | `bool` | OS state indicated CPU activity. |
| `cpu_unknown` | `bool` | Recorded unknown-state flag. All-mode capture does not set this flag for failed CPU-state reads. |
| `gil_requested` | `bool` | Thread waited to acquire the GIL. |
| `has_exception` | `bool` | An exception was active, during propagation or inside an `except` block. |
| `in_gc` | `bool` | An interpreter in the sample was in garbage collection. This flag describes interpreter state, not each thread's activity. |

`Sample` is iterable over [`Frame`](#chronon.types.Frame) objects, ordered
**innermost (leaf) first**. `sample[0]` is the function active at capture time. `sample[-1]` (via iteration) is the outermost caller.
`len(sample)` returns the number of frames. Indexing with `sample[i]`
is supported.

The status flags are the mechanism behind
[`SamplingMode`](#chronon.types.SamplingMode) filtering: `CpuOnly` keeps
samples where `on_cpu` is true, `GilOnly` keeps samples where `has_gil`
is true, and so on. They are also available for your own analysis. For
example, filtering samples to find threads that held the GIL while not
on CPU (a sign of lock contention).

---

### `chronon.types.Frame` {#chronon.types.Frame}

```python
class chronon.types.Frame
```

A single stack frame from a recorded profile. Represents one level in
the call stack at the time a sample was taken.

You get frames when you iterate over a [`Sample`](#chronon.types.Sample) or
indexing into it.

#### Properties

| Property | Type | Description |
|----------|------|-------------|
| `file` | `str` | Source file path. For Python frames, this is the `.py` file. For native frames (when `native=True` was used), this can be a shared library path like `/usr/lib/libblas.so`. |
| `function` | `str` | Function name. |
| `line` | `int` | Line number being executed (1-indexed). |
| `end_line` | `int \| None` | End line of the current statement, or `None` if unavailable. Populated with `opcodes=True`. |
| `column` | `int \| None` | Column offset in UTF-8 bytes (0-indexed), or `None` if unavailable. Populated with `opcodes=True` when CPython's line table provides column info. |
| `end_column` | `int \| None` | End column offset in UTF-8 bytes, or `None`. Populated with `opcodes=True`. |
| `opcode` | `int \| None` | Bytecode opcode (0--254) being executed, or `None` if opcode capture was not enabled. See [`profile_process(opcodes=True)`](#chronon.profile_process). |
| `is_native` | `bool` | `True` if this is a native (C/C++/Rust) frame, `False` for Python. Only meaningful for profiles captured with `native=True`. |

`repr(frame)` and `str(frame)` both return human-readable
representations.

!!! tip "Column data for sub-line precision"

    The `column` and `end_column` fields, combined with `opcode`, let
    you pinpoint exactly which expression on a line is hot. Enable
    `opcodes=True` to record these fields.

---

### `chronon.types.SampleIter` {#chronon.types.SampleIter}

```python
class chronon.types.SampleIter
```

Iterator over [`Sample`](#chronon.types.Sample) objects. Returned by
`Profile.__iter__()`. Implements the standard iterator protocol
(`__iter__`, `__next__`) and exposes
`__length_hint__()` so containers like `list()` can pre-allocate.

You normally do not construct one directly: use `for sample in profile`.

---

### `chronon.types.FrameIter` {#chronon.types.FrameIter}

```python
class chronon.types.FrameIter
```

Iterator over [`Frame`](#chronon.types.Frame) objects. Returned by
`Sample.__iter__()`. Implements the standard iterator protocol and
exposes `__length_hint__()`.

You normally do not construct one directly: use `for frame in sample`.

---

### `chronon.types.Profiler` {#chronon.types.Profiler}

```python
class chronon.types.Profiler(
    pid: int,
    native: bool = False,
    mode: SamplingMode = SamplingMode.All,
    blocking: bool = False,
    subinterpreters: bool = False,
)
```

Live profiler that attaches to an active Python process for on-demand
single-shot sampling.

Unlike [`profile_process()`](#chronon.profile_process), which runs a
background sampling loop and writes to a file, and
[`stream_process()`](#chronon.stream_process), which provides structured
per-tick iteration, `Profiler` gives you direct control: you decide when
to sample and what to do with each snapshot. The profiler attaches once
at construction time and stays attached for the lifetime of the object.

```python
profiler = chronon.types.Profiler(pid=12345)
threads = profiler.sample()
for t in threads:
    top = t.frames[0].function if t.frames else "(idle)"
    print(f"Thread {t.id}: {top}")
```

#### Constructor parameters

| Name | Type | Default | Description |
|------|------|---------|-------------|
| `pid` | `int` | *required* | Process ID of the target Python process. |
| `native` | `bool` | `False` | Enable native (C/C++/Rust) stack unwinding. |
| `mode` | [`SamplingMode`](#chronon.types.SamplingMode) | `SamplingMode.All` | Filtering mode for which threads/states to include in samples. |
| `blocking` | `bool` | `False` | Use blocking mode for atomic snapshots. |
| `subinterpreters` | `bool` | `False` | Include all Python interpreters. By default, capture only the main interpreter. |

**Raises:**

- `ValueError` if the PID is not positive.
- `PermissionError` if the OS denies access to the target.
- `RuntimeError` if target discovery or attachment fails.

#### `Profiler.sample` {#chronon.types.Profiler.sample}

```python
Profiler.sample() -> list[ThreadSnapshot]
```

Take a single snapshot of all threads in the target process.

Returns a list of [`ThreadSnapshot`](#chronon.types.ThreadSnapshot) objects,
one per active thread. Each object contains the thread's ID, runtime
status flags (GIL, CPU, GC, exception), and the full call stack as a
list of [`FrameSnapshot`](#chronon.types.FrameSnapshot) entries.

Because the `Profiler` stays attached between calls, there is no
re-attach overhead. This makes repeated sampling less expensive than repeated `profile_process()` calls.

**Returns:** `list[`[`ThreadSnapshot`](#chronon.types.ThreadSnapshot)`]`

See [How-To: Stream live data](how-to.md#how-to-stream-live-data-without-saving-to-disk)
for usage patterns such as watchdogs and monitoring dashboards.

#### `Profiler.python_version` {#chronon.types.Profiler.python_version}

```python
Profiler.python_version() -> tuple[int, int, int]
```

Get the Python version of the attached process.

```python
major, minor, micro = profiler.python_version()
print(f"Target is Python {major}.{minor}.{micro}")
```

**Returns:** `tuple[int, int, int]` with `(major, minor, micro)`.

---

## Type definitions

These typed classes define the structure of data returned by the
profiling API. Import them for type annotations in your analysis code:

```python
from chronon.types import (
    ThreadSnapshot,
    FrameSnapshot,
    HeatmapData,
    RuntimeStats,
    CollapsedStack,
    LineOpcodeStat,
    OpcodePosition,
)
```

### `chronon.types.ThreadSnapshot` {#chronon.types.ThreadSnapshot}

```python
class ThreadSnapshot
```

Thread state snapshot returned by
[`Profiler.sample()`](#chronon.types.Profiler.sample) and found inside
[`SampleRecord.threads`](#chronon.types.SampleRecord).

Each object represents one thread at the instant of sampling. The
status flags describe the thread's activity. The `frames` list tells
you where it was in the code.

| Property | Type | Description |
|----------|------|-------------|
| `id` | `int` | OS thread ID. |
| `interpreter_id` | `int` | Interpreter owning the innermost Python stack segment. With `subinterpreters=True`, boundary frames identify the other interpreters on a shared OS thread. |
| `has_gil` | `bool` | Thread currently holds the GIL. |
| `on_cpu` | `bool` | OS state indicates CPU activity. |
| `cpu_unknown` | `bool` | Recorded unknown-state flag. Wall mode and all mode do not set this flag for failed CPU-state reads. |
| `gil_requested` | `bool` | Thread waits to acquire the GIL. |
| `has_exception` | `bool` | An exception is active. |
| `in_gc` | `bool` | An interpreter in the snapshot is in garbage collection. This flag describes interpreter state, not each thread's activity. |
| `frames` | `list[`[`FrameSnapshot`](#chronon.types.FrameSnapshot)`]` | Captured Python and optional native frames, innermost (leaf) first. Empty if capture produced no frames. |

This is the live/streaming API's equivalent of
[`Sample`](#chronon.types.Sample). `Sample` has richer recorded data (`column`,
`end_line`, `opcode`). See
[Concepts: Live vs recorded data](concepts.md#live-data-vs-recorded-data)
for more.

---

### `chronon.types.FrameSnapshot` {#chronon.types.FrameSnapshot}

```python
class FrameSnapshot
```

A single stack frame within a
[`ThreadSnapshot`](#chronon.types.ThreadSnapshot).

| Property | Type | Description |
|----------|------|-------------|
| `function` | `str` | Function name. |
| `file` | `str` | Source file path (or shared library path for native frames). |
| `line` | `int` | Current line number. |
| `is_native` | `bool` | `True` if this is a native (C/C++/Rust) frame, `False` for Python. Only meaningful when the `Profiler` or `stream_process()` was created with `native=True`. |

This is the live/streaming API's equivalent of [`Frame`](#chronon.types.Frame).
The recorded `Frame` object has additional fields (`end_line`, `column`,
`end_column`, `opcode`) that live frames do not carry.

---

### `chronon.types.HeatmapData` {#chronon.types.HeatmapData}

```python
class HeatmapData
```

Aggregated analysis data used internally by visualization functions.
Contains pre-computed timing, statistics, and stack data.

| Property | Type | Description |
|----------|------|-------------|
| `cumulative_line_times` | `dict[int, int]` | Mapping of line number to cumulative time in microseconds. Includes time in callees. |
| `self_line_times` | `dict[int, int]` | Mapping of line number to self time in microseconds. Only the leaf frame. |
| `opcode_stats` | `list[`[`LineOpcodeStat`](#chronon.types.LineOpcodeStat)`]` | Per-line/per-opcode breakdown. Empty if `opcodes=False`. |
| `runtime_stats` | [`RuntimeStats`](#chronon.types.RuntimeStats) | Aggregate runtime statistics across all samples. |
| `collapsed_stacks` | `list[`[`CollapsedStack`](#chronon.types.CollapsedStack)`]` | Collapsed stack traces with counts, suitable for flamegraph tools. |

---

### `chronon.types.RuntimeStats` {#chronon.types.RuntimeStats}

```python
class RuntimeStats
```

Aggregate runtime statistics, available via
[`HeatmapData.runtime_stats`](#chronon.types.HeatmapData).

All values are sample counts. Divide by `total_samples` to get
percentages. Note that these counters are **not mutually exclusive**: a
single sample can contribute to multiple fields (e.g., a thread can be
`on_cpu` and `gil_held` at the same time).

| Property | Type | Description |
|----------|------|-------------|
| `total_samples` | `int` | Total number of samples in the profile. |
| `gil_held` | `int` | Samples where the thread held the GIL. |
| `gil_requested` | `int` | Samples where the thread was *waiting* for the GIL (contention indicator). |
| `on_cpu` | `int` | Samples with OS state that indicates CPU activity. |
| `cpu_unknown` | `int` | Samples with a recorded unknown-state flag. Failed all-mode CPU-state reads do not set this flag. |
| `has_exception` | `int` | Samples during exception handling. |
| `gc_samples` | `int` | Samples during garbage collection. |

!!! tip "Quick CPU vs I/O check"

    Use a binary capture from CLI `--mode all` for this calculation.

    ```python
    profile = chronon.read_profile("profile.bin")
    if profile.sample_count:
        cpu_pct = sum(s.on_cpu for s in profile) / profile.sample_count * 100
        print(f"On CPU: {cpu_pct:.0f}% of samples")
    else:
        print("No samples collected")
    ```

    A high percentage indicates compute activity. A low percentage can indicate
    I/O or lock waits. This is a fraction of thread samples, not machine CPU capacity.
    Failed CPU-state reads in all mode leave `on_cpu=False` without a separate
    `cpu_unknown` flag. They can reduce this estimate.

    See [How-To: CPU-bound or I/O-bound](how-to.md#how-to-understand-whether-your-code-is-cpu-bound-or-io-bound)
    for the full interpretation guide.

---

### `chronon.types.CollapsedStack` {#chronon.types.CollapsedStack}

```python
class CollapsedStack
```

One collapsed stack entry with a unique call stack and the
number of times it was observed.

| Property | Type | Description |
|----------|------|-------------|
| `stack` | `str` | Semicolon-separated frame string in the format `function (file:line)`. Compatible with [flamegraph.pl](https://github.com/brendangregg/FlameGraph) and [Speedscope](https://www.speedscope.app/). |
| `count` | `int` | Number of samples with this exact stack. |

See [How-To: Export profile data](how-to.md#how-to-export-profile-data-for-external-tools)
for a complete export workflow.

---

### `chronon.types.LineOpcodeStat` {#chronon.types.LineOpcodeStat}

```python
class LineOpcodeStat
```

Per-line/per-opcode aggregate from opcode analysis, found inside
[`HeatmapData.opcode_stats`](#chronon.types.HeatmapData).

Each row describes one `(line, opcode)` aggregate and carries a list of
column-span counts for sub-line precision.

| Property | Type | Description |
|----------|------|-------------|
| `line` | `int` | Source line number. |
| `opcode` | `int` | Bytecode opcode value. |
| `count` | `int` | Total hit count for this line/opcode combination. |
| `positions` | `list[`[`OpcodePosition`](#chronon.types.OpcodePosition)`]` | Column-level position data. |

---

### `chronon.types.OpcodePosition` {#chronon.types.OpcodePosition}

```python
class OpcodePosition
```

Column-span aggregate within a
[`LineOpcodeStat`](#chronon.types.LineOpcodeStat).

Column offsets are 0-indexed UTF-8 byte offsets, matching CPython's code
object conventions.

| Property | Type | Description |
|----------|------|-------------|
| `column` | `int` | Start column offset (0-indexed, UTF-8 bytes). |
| `end_column` | `int` | End column offset. |
| `count` | `int` | Number of samples hitting this specific column span. |

See [How-To: Per-opcode hotspot data](how-to.md#how-to-capture-and-analyze-per-opcode-hotspot-data)
for a complete workflow.

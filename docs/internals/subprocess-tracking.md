# Subprocess Tracking

Many Python applications spawn child processes: through
`multiprocessing`, `subprocess`, `concurrent.futures.ProcessPoolExecutor`,
or other mechanisms. With `--subprocesses`, Chronon automatically discovers
these children and spawns a separate profiler for each one. This page
describes how that machinery works internally for Chronon's normal sampler.
In `--perf` mode, `--subprocesses` is handled by perf child-process
inheritance instead.

For user-facing documentation, see the
[How-To: Profile subprocesses](../guide/how-to.md#how-to-profile-subprocesses) and
[Guide: CLI Reference](../guide/cli-reference.md).

---

## Child discovery

The first step is finding child processes of the profiled target. The
mechanism is platform-specific.

### On Linux

Chronon tries two approaches, in order:

**1. `/proc/<pid>/task/<tid>/children` (fast path).** If the kernel was
built with `CONFIG_PROC_CHILDREN`, each thread has a `children` file that
lists the PIDs of its direct children as whitespace-separated integers.
Chronon iterates over every thread in `/proc/<pid>/task/` and reads each
thread's `children` file. Because multiple threads can report the same
child PID, the results are deduplicated.

**2. `/proc` scan (fallback).** If no `children` file was readable (the
kernel option is disabled or the filesystem entry doesn't exist), Chronon
falls back to scanning the entire `/proc` directory. For each numeric
entry, it reads `/proc/<candidate>/stat`, parses field 4 (the parent PID,
which appears after the closing `)` of the command name), and checks
whether it matches the target PID. This is slower but works on any Linux
kernel.

### On macOS

Chronon uses the `proc_listchildpids()` system call from `libproc`. This
is a two-phase call: first with a null buffer to get the count of children,
then with an allocated buffer to retrieve the actual PIDs. The buffer is
truncated to the actual number of PIDs returned by the kernel.

---

## The child process monitor

Child discovery is wrapped in a monitor that adds **deduplication** and
**capacity limiting** on top of the raw platform-specific discovery.

The monitor keeps a list of every PID it has ever seen. Each poll returns
only **newly discovered** PIDs, PIDs not seen in any previous poll. The
algorithm:

1. If the monitor has already seen 100 PIDs (the capacity limit), return
   immediately. No further children will be tracked.
2. Call the platform's child discovery function.
3. For each returned PID, check whether it has been seen before. If not,
   record it and include it in the results.
4. Stop mid-iteration if the capacity limit is reached.

The seen-PID list uses a simple linear scan for deduplication. This is
efficient because the list is bounded at 100 entries, well below the
threshold where more complex data structures would pay off.

The monitor does not own a thread. The caller drives the polling cadence.

---

## The tracker thread

Chronon creates a dedicated background thread for subprocess discovery.
This thread runs a simple loop:

1. Poll the monitor for newly discovered child PIDs.
2. For each new PID, decide whether to profile it (see filtering below).
3. If eligible, spawn a new Chronon instance for that child.
4. Sleep for the configured poll interval, or break immediately if a
   shutdown signal arrives.

**Python filtering.** In the default mode, newly discovered PIDs do
not get probed immediately. They enter a pending queue and the tracker
gives each one a **Python readiness grace window** -- `3 ×
--startup-timeout`, with a 1.5-second floor -- to load Python and
expose `_PyRuntime`. Children that pass the check inside that window
get a profiler attached. Children that exit or vanish before attach are
reported as `exited before attach`; children that remain alive but never
expose `_PyRuntime` within the window are reported as `never became
Python`. Both cases emit subprocess warnings and are included in the
shutdown summary. When
`--native-only` is active, this gating is bypassed and all children
are profiled regardless of whether they run Python.

**Shutdown signaling.** The sleep between polls doubles as a shutdown
listener: when the main profiling session ends, it signals the tracker
thread to exit immediately rather than waiting for the next poll interval
to elapse.

---

## Spawning child profilers

When a new child PID passes filtering, Chronon launches a new
`chronon run --pid <child_pid>` process. The child profiler is a fully
independent Chronon instance.

### Configuration propagation

The parent's CLI flags are passed through to the child:
these come directly from `chronon run` options in
[Guide: CLI Reference](../guide/cli-reference.md).

| Flag | Propagated |
|------|-----------|
| `--format` | Yes, same output format |
| `--binary-compression` | Yes, same binary compression setting |
| `--rate` | Yes, same sample rate |
| `--mode` | Yes, same profiling mode (wall, cpu, gil, etc.) |
| `--native` / `--native-only` | Yes |
| `--no-gc` | Yes |
| `--blocking` | Yes |
| `--gecko-skip-idle` | Yes |
| `--show-stats` | No; child profilers run as internal helpers, and user-facing stats are owned by the root run |
| `--subprocesses` | Yes, enables recursive tracking |
| `--poll-interval` | Yes, same discovery cadence |

The child's stdin and stdout are redirected to null; stderr is inherited so
status messages are visible to the user.

### Output file naming

Each child gets a unique output file. The PID is inserted before the first
extension in the parent's output path:

| Parent output | Child PID | Child output |
|---------------|-----------|--------------|
| `profile.svg` | 1234 | `profile.1234.svg` |
| `output.gecko.json` | 1234 | `output.1234.gecko.json` |
| `profile` | 1234 | `profile.1234` |

### Recursive tracking

Because `--subprocesses` and `--poll-interval` are propagated to each child
profiler, children automatically track their own descendants. A grandchild
process spawned by a child will be discovered by the child's tracker
thread, which will spawn yet another Chronon instance. This continues to
arbitrary depth, limited only by the per-instance capacity of 100 tracked
children.

```
chronon (root, --subprocesses)
  ├── chronon --pid 1001 --subprocesses     ← child tracker
  │    └── chronon --pid 2001 --subprocesses  ← grandchild tracker
  └── chronon --pid 1002 --subprocesses     ← child tracker
```

---

## Shutdown sequence

When profiling ends (the root process exits, the duration expires, or the
user presses Ctrl+C), the tracker thread exits its loop and returns the
list of spawned child processes. The shutdown then proceeds in three
phases:

**1. Signal.** Every child profiler receives `SIGINT`. This triggers
Chronon's normal graceful shutdown in each child, causing it to finalize
and write its output file.

**2. Wait.** The parent polls each child every 100 ms, up to a deadline
of **30 seconds**. Children that exit within this window are removed from
the pending list.

**3. Force kill.** Any child profiler still running after the 30-second
timeout is forcibly terminated. This ensures the parent never hangs
indefinitely waiting for a stuck child.

Because each child profiler may itself have spawned grandchild profilers,
the `SIGINT` propagates recursively: each child's tracker thread will shut
down its own children using the same three-phase sequence.

---

## Reporting outcomes

Subprocess attach attempts can fail for several distinct reasons, and
collapsing them into a single "child profiler died" message would hide
useful diagnostic detail. Chronon classifies each spawned child by
outcome and prints a per-category summary at the end of the run:

| Category | Meaning |
|----------|---------|
| **discovered** | Total number of children the tracker observed |
| **attached** | Children that successfully became a profiled session |
| **exited before attach** | Child died before the attach handshake completed |
| **never became Python** | Stayed alive past the grace window without exposing `_PyRuntime` |
| **failed to attach** | Attach handshake itself returned an error (permissions, ptrace conflict, etc.) |

Child profilers cooperate with this classification by exiting with
specific status codes when they themselves detect failure modes the
parent cannot easily distinguish:

| Exit code | Meaning |
|-----------|---------|
| `40` | The target process disappeared before attach completed |
| `42` | The attach itself failed (the target was alive but unprofileable) |

The parent maps these codes back into the `exited before attach` and
`failed to attach` columns of the summary so that transient races
(target exiting between discovery and attach) are not reported as
warnings.

---

## Design constraints

**Bounded scaling.** The capacity limit of 100 children per tracker
instance prevents runaway resource consumption when a program forks
thousands of short-lived children (e.g. a shell script in a loop). Once
the limit is reached, new children are silently ignored.

**Independent instances.** Each child profiler is a separate OS process
with its own memory, its own sampling loop, and its own output file. There
is no shared state between parent and child profilers beyond the initial
CLI arguments. This means a crash in a child profiler cannot affect the
parent, and vice versa.

**Default poll interval.** The default discovery interval in the CLI is
500 ms. Lower values detect short-lived children more reliably but
increase the frequency of `/proc` reads or `proc_listchildpids()` calls.

## See also

- [Guide: How-To Guides](../guide/how-to.md#how-to-profile-subprocesses)
- [Guide: CLI Reference](../guide/cli-reference.md)
- [Sampling Python](sampling-python.md)

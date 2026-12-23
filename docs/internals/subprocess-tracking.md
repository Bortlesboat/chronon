# Subprocess Tracking

Many Python applications spawn child processes: through
`multiprocessing`, `subprocess`, `concurrent.futures.ProcessPoolExecutor`,
or other mechanisms. With `--subprocesses`, Chronon automatically discovers
these children and spawns a separate profiler for each one. This page
describes discovery, worker control, and shutdown for Chronon's normal sampler.
In `--perf` mode, `--subprocesses` is handled by perf child-process
inheritance instead.

For user-facing documentation, see the
[How-To: Profile subprocesses](../guide/how-to.md#how-to-profile-subprocesses) and
[Guide: CLI Reference](../guide/cli-reference.md).

---

## Child discovery

The root profiler reads a system-wide process table and follows parent links
to find every descendant of the target, including workers behind non-Python
launchers. The table includes each process's PID, parent PID, process group,
and start time.

### On Linux

Chronon scans numeric entries in `/proc` and reads `/proc/<pid>/stat`.
It parses fields after the closing `)` of the command name, which may
itself contain spaces and parentheses.

### On macOS

Chronon reads `sysctl(KERN_PROC_ALL)`. Unlike `proc_pidinfo`, this also
reports zombies, so the tracker can notice a process that exited before
attachment.

---

## The child process monitor

`ChildProcessMonitor` keeps a hash set of known PIDs. Each poll removes
PIDs absent from the current process table, follows parent links until
no further descendants are found, and returns newly discovered PIDs
in sorted order. The profiler and its helper processes are excluded.

If a launcher exits before a poll, its worker may no longer have a parent
link to the target. Chronon can still recognise a younger worker in a known
process group if it was adopted by init or, on Linux, an ancestor of the
target. A worker that leaves the process group before discovery can be
missed. An unrelated process in the same group can also be included.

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

**Python filtering.** In the default mode, newly discovered PIDs enter
a pending queue. The tracker gives each one a **Python readiness grace
window**, `3 ×
--startup-timeout`, with a 1.5-second floor -- to load Python and
expose `_PyRuntime`. Children that pass the check inside that window
get a profiler attached. Children that exit or vanish before attach are
reported as `exited before attach`; children that remain alive but never
expose `_PyRuntime` within the window are reported as `never became
Python`. Both cases emit subprocess warnings and are included in the
shutdown summary. When
`--native-only` is active, this gating is bypassed and all children
are profiled regardless of whether they run Python.

In the default mode on Linux, a child started with `vfork` or `posix_spawn` is
not ready until it calls `exec`. Until then it runs on its parent's memory, and
a profiler would capture the parent's stacks.

**Shutdown signaling.** The wait between polls also receives shutdown
signals. When the main profiling session ends, it signals the tracker
thread to exit without waiting for the next poll interval to elapse.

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
| `--format` | Yes; with `--merge`, workers write binary spools for root replay |
| `--binary-compression` | Yes, same binary compression setting |
| `--rate` | Yes, same sample rate |
| `--mode` | Yes. For merged Gecko output, workers use `--mode all` for the binary spools |
| `--native` / `--native-only` | Yes |
| `--no-gc` | Yes |
| `--blocking` | Yes |
| `--gecko-skip-idle` | Only for direct Gecko output. With `--merge`, the root applies the filter during replay |
| `--show-stats` | No; child profilers run as internal helpers, and user-facing stats are owned by the root run |
| `--subprocesses` | No; the root owns discovery |
| `--poll-interval` | No; only the root runs a tracker |

The child's stdin and stdout are redirected to null, except when stdin carries
the target's memory file, see below. stderr is inherited so status messages are
visible to the user.

### Access to the target on Linux

Under the default Yama `ptrace_scope` of 1, a process can only access its own
descendants. The targets descend from the root profiler, but not from the child
profilers, as long as they stay within its process subtree. A worker re-parented
to `init` after an intervening process such as a launching shell exits is no
longer a descendant, and the root cannot open its `/proc/<pid>/mem` under
`ptrace_scope` 1. The kernel checks this when a process opens `/proc/<pid>/mem`, not
when it reads from the open file. The root therefore opens the file and passes
it to the child profiler as stdin. A child profiler that can open the file
itself ignores the one it received and uses `process_vm_readv`.

The open file covers memory access only. With `--blocking`, `--native`,
`--native-only`, or `--syscalls`, child profilers need a `ptrace_scope` of 0,
`CAP_SYS_PTRACE`, or root.

### Output file naming

Each child gets a unique output file. The PID is inserted before the first
extension in the parent's output path:

| Parent output | Child PID | Child output |
|---------------|-----------|--------------|
| `profile.svg` | 1234 | `profile.1234.svg` |
| `output.gecko.json` | 1234 | `output.1234.gecko.json` |
| `profile` | 1234 | `profile.1234` |

### One root tracker

The root starts every worker profiler directly. Each worker only samples
its own target, so a worker's profile continues when its Python parent exits.
All worker output paths derive from the root output path and the worker PID.

```
chronon (root, --subprocesses)
  ├── chronon run --pid 1001
  ├── chronon run --pid 2001
  └── chronon run --pid 1002
```

### Runtime control

With `--control`, each worker binds a Unix socket in the root's control
directory. The root sends `snapshot`, `enable`, and `disable` directly
to those sockets in parallel. Replies count acknowledgements and failures.
Workers write their own snapshots; with `--merge`, the root combines their
binary spools after the broadcast finishes.

Before applying pause or resume, the root atomically writes the requested
collection state to the control directory. A worker reads that state once,
after binding its socket and before sampling. A worker missed by a broadcast
therefore inherits the new state at startup. Pausing also releases outstanding
target thread stops before waiting for worker replies.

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

The root signals and waits for all worker profilers directly. Workers remove
their sockets on exit; the root removes the control directory after shutdown.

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

**Discovery capacity.** The tracker skips discovery polls while at least
100 worker profilers are running. Exited profilers no longer count toward
that threshold. This is a discovery gate, not a strict per-batch limit.

**Independent instances.** Each child profiler is a separate OS process
with its own memory, its own sampling loop, and its own output file. There
is no shared sampler memory. Workers communicate with the root through control
sockets, the startup collection-state file, and merge spools when enabled.

**Default poll interval.** The default discovery interval in the CLI is
500 ms. Lower values detect short-lived children more reliably but
increase the frequency of `/proc` scans or `sysctl` calls.

## See also

- [Guide: How-To Guides](../guide/how-to.md#how-to-profile-subprocesses)
- [Guide: CLI Reference](../guide/cli-reference.md)
- [Sampling Python](sampling-python.md)

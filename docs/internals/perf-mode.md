# Sampling with `--perf`

Chronon's native engine suspends target threads and reads their memory for stack capture.
Perf mode uses a different engine.

In perf mode, the kernel captures samples from the target process.

Kernel capture changes which data Chronon can collect.
Perf mode measures CPU time because the kernel captures samples only while the target executes on a CPU.
It can also include kernel stacks alongside user-space stacks.
Access depends on kernel permissions, memory budgets, and other system limits.

This page explains Chronon's `--perf` implementation.
It covers `perf_event_open(2)`, shared ring buffers, native stack capture, and Python integration.

!!! note "Scope"
    Perf mode is Linux only, and `chronon run --perf` selects a whole
    different capture engine instead of a different configuration for the ordinary sampler. The
    options that shape Chronon's own sampler (`--mode`, `--blocking`,
    `--native`, and the rest) are rejected in perf mode. See
    [CLI Reference](../guide/cli-reference.md#stack-options) for the full list.

---

### How perf mode works

Perf mode uses the `perf_event_open(2)` system call. Chronon requests
software `cpu-clock` events for the target. This clock advances while the
target thread executes on a CPU. Kernel execution also counts when enabled.
At each sample event, the kernel records the registers and part of the stack
in a shared ring buffer. Chronon drains that buffer and processes the records.

<figure class="chr-fig">
<svg viewBox="0 0 760 300" role="img" aria-labelledby="f1-title f1-desc">
  <title id="f1-title">Pull sampling compared with push sampling</title>
  <desc id="f1-desc">Chronon's default engine reads target memory on its own schedule. In perf mode, CPU-clock events deliver samples through a shared ring buffer.</desc>
  <defs>
    <marker id="f1-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <rect class="fig-panel" x="10" y="12" width="740" height="120" rx="10"/>
  <text class="t-title" x="30" y="36">DEFAULT ENGINE: CHRONON PULLS</text>
  <rect class="fig-box fig-box--accent" x="34" y="56" width="170" height="54" rx="6"/>
  <text x="119" y="80" text-anchor="middle">chronon</text>
  <text class="t-sm" x="119" y="98" text-anchor="middle">its own timer</text>
  <rect class="fig-box" x="556" y="56" width="170" height="54" rx="6"/>
  <text x="641" y="80" text-anchor="middle">target process</text>
  <text class="t-sm" x="641" y="98" text-anchor="middle">Python-only, non-blocking</text>
  <line class="fig-line" x1="214" y1="83" x2="546" y2="83" marker-end="url(#f1-arrow)"/>
  <text class="t-mono" x="380" y="72" text-anchor="middle">process_vm_readv(2)</text>
  <text class="t-sm" x="380" y="102" text-anchor="middle">the profiler decides when a sample happens</text>

  <rect class="fig-panel" x="10" y="148" width="740" height="140" rx="10"/>
  <text class="t-title" x="30" y="172">PERF MODE: THE KERNEL PUSHES</text>
  <rect class="fig-box fig-box--accent" x="34" y="192" width="152" height="56" rx="6"/>
  <text x="110" y="216" text-anchor="middle">chronon</text>
  <text class="t-sm" x="110" y="234" text-anchor="middle">drains what arrived</text>
  <rect class="fig-box" x="218" y="192" width="152" height="56" rx="6"/>
  <text x="294" y="216" text-anchor="middle">ring buffer</text>
  <text class="t-sm" x="294" y="234" text-anchor="middle">shared mapping</text>
  <rect class="fig-box" x="402" y="192" width="152" height="56" rx="6"/>
  <text x="478" y="216" text-anchor="middle">kernel</text>
  <text class="t-sm" x="478" y="234" text-anchor="middle">sample handler</text>
  <rect class="fig-box" x="586" y="192" width="152" height="56" rx="6"/>
  <text x="662" y="216" text-anchor="middle">CPU core</text>
  <text class="t-sm" x="662" y="234" text-anchor="middle">running your thread</text>
  <line class="fig-line" x1="214" y1="220" x2="190" y2="220" marker-end="url(#f1-arrow)"/>
  <line class="fig-line" x1="398" y1="220" x2="374" y2="220" marker-end="url(#f1-arrow)"/>
  <line class="fig-line" x1="582" y1="220" x2="558" y2="220" marker-end="url(#f1-arrow)"/>
  <text class="t-sm" x="200" y="270" text-anchor="middle">poll, drain</text>
  <text class="t-sm" x="386" y="270" text-anchor="middle">one record per sample</text>
  <text class="t-sm" x="570" y="270" text-anchor="middle">CPU-clock event</text>
</svg>
<figcaption>In the default engine Chronon reaches into the target. In perf mode the kernel hands work to Chronon.</figcaption>
</figure>

**Threads produce samples only during CPU execution.**
The CPU clock does not advance while the thread sleeps or waits for I/O.
Perf mode therefore excludes that idle time.
A mostly blocked program can produce an almost empty profile.

CLI `--mode cpu` also selects CPU activity, but it uses Chronon's own sampler and OS state filters.
Perf mode uses CPU-clock events from the kernel.

| | Default engine | `--perf` |
|---|---|---|
| Who schedules a sample | Chronon's timer | A CPU-clock event |
| Time base | Wall clock | CPU time |
| Idle threads appear | Yes | No |
| Target is stopped | Only with `--blocking` or `--native` | Once, briefly, at attach |
| Stack capture | Read from target memory | Copied by the kernel into a record |
| Kernel frames | Not available | Available with permission |
| Child processes | One capture per child | Inherited into the same recording |

---

## Performance events

Linux perf supports hardware events, such as CPU cycles, and software events,
such as CPU time. Hardware events use the CPU's Performance Monitoring Unit
(PMU). Software `cpu-clock` events use kernel timers and do not require a PMU.
Both use the `perf_event_open(2)` interface.

Chronon selects `PERF_TYPE_SOFTWARE` with `PERF_COUNT_SW_CPU_CLOCK`.
It does not attempt hardware-cycle events first.
Hardware-cycle samples from kernel execution can contain inconsistent saved
user registers and stacks. CPU-clock events avoid this source of incorrect
callers in generated code. See [Linux JIT code](native-unwinding.md#linux-jit-code).

### Counting versus sampling

A counter records an event total. A sample also records the thread's state
at an event. The perf interface supports two sample schedules:

- **By period.** Request one sample after a fixed event count.
  For a CPU-clock event, the period measures CPU time in nanoseconds.
- **By frequency.** Request a target number of samples per second of CPU time.
  The kernel adjusts the period to approach that frequency.

Chronon uses frequency mode. `--rate 100` requests approximately 100 samples
per second for each thread that continuously executes on a CPU.
Two busy threads can produce approximately 200 samples per second together.
A thread that executes half the time produces approximately 50.

!!! info "Kernel sample rate limits"
    `/proc/sys/kernel/perf_event_max_sample_rate` limits the rate for unprivileged events.
    The kernel can lower this limit if capture uses too much CPU time.
    Chronon reads the limit before it opens events and reduces `--rate` if necessary.
    A warning reports the selected rate.
    `--rate 0` and `--rate max` select the current limit.

Software events still require Linux perf permissions. Container policies,
seccomp filters, and kernel resource limits can prevent capture even when
the machine supports CPU-clock events.

---

## Opening the events

`perf_event_open(2)` accepts an event configuration, a target, and flags.
It returns a file descriptor for event control through `ioctl` and for count reads.
For sample capture, `mmap(2)` maps the event buffer into the profiler.

The target is identified as a PID-CPU pair:

```
perf_event_open(&attr, pid, cpu, group_fd, flags)
                       ^^^  ^^^
```

- `pid` selects which task to follow. A specific thread id means "count only
  while this thread runs". `-1` means every task on the machine, which needs
  privileges.
- `cpu` selects which core to count on. `-1` means "follow the task wherever
  the scheduler puts it", and a specific core means "count only what happens
  here".

There are a bunch of special values you can set. For example you can set `cpu =
-1` to reach all CPUs. This option makes sense if you only want to get the raw
values of the counters and not to do any sampling.

Perf events track thread and CPU pairs.
A thread can execute on different cores, so capture needs events for those combinations.
On a 16-core machine, three target threads need 48 file descriptors before the first sample.

<figure class="chr-fig">
<svg viewBox="0 0 760 360" role="img" aria-labelledby="f2-title f2-desc">
  <title id="f2-title">One perf event per thread per CPU, sharing one ring buffer per CPU</title>
  <desc id="f2-desc">A grid of events with threads as rows and CPUs as columns. The first event opened on each CPU owns that CPU's ring buffer; every other event on the same CPU is redirected into it.</desc>
  <defs>
    <marker id="f2-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
    <marker id="f2-arrow-accent" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
      <path class="fig-head fig-head--accent" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <rect class="fig-panel" x="10" y="10" width="740" height="336" rx="10"/>
  <text class="t-title" x="30" y="34">ONE EVENT PER (THREAD × CPU)</text>

  <text class="t-sm" x="250" y="60" text-anchor="middle">CPU 0</text>
  <text class="t-sm" x="372" y="60" text-anchor="middle">CPU 1</text>
  <text class="t-sm" x="494" y="60" text-anchor="middle">CPU 2</text>
  <text class="t-sm" x="616" y="60" text-anchor="middle">CPU 3</text>

  <text class="t-sm" x="180" y="93" text-anchor="end">main thread</text>
  <text class="t-sm" x="180" y="138" text-anchor="end">worker 1</text>
  <text class="t-sm" x="180" y="183" text-anchor="end">worker 2</text>

  <rect class="fig-box fig-box--accent" x="198" y="72" width="104" height="30" rx="4"/>
  <rect class="fig-box fig-box--accent" x="320" y="72" width="104" height="30" rx="4"/>
  <rect class="fig-box fig-box--accent" x="442" y="72" width="104" height="30" rx="4"/>
  <rect class="fig-box fig-box--accent" x="564" y="72" width="104" height="30" rx="4"/>
  <text class="t-mono t-accent" x="250" y="92" text-anchor="middle">fd</text>
  <text class="t-mono t-accent" x="372" y="92" text-anchor="middle">fd</text>
  <text class="t-mono t-accent" x="494" y="92" text-anchor="middle">fd</text>
  <text class="t-mono t-accent" x="616" y="92" text-anchor="middle">fd</text>

  <rect class="fig-box" x="198" y="117" width="104" height="30" rx="4"/>
  <rect class="fig-box" x="320" y="117" width="104" height="30" rx="4"/>
  <rect class="fig-box" x="442" y="117" width="104" height="30" rx="4"/>
  <rect class="fig-box" x="564" y="117" width="104" height="30" rx="4"/>
  <text class="t-mono" x="250" y="137" text-anchor="middle">fd</text>
  <text class="t-mono" x="372" y="137" text-anchor="middle">fd</text>
  <text class="t-mono" x="494" y="137" text-anchor="middle">fd</text>
  <text class="t-mono" x="616" y="137" text-anchor="middle">fd</text>

  <rect class="fig-box" x="198" y="162" width="104" height="30" rx="4"/>
  <rect class="fig-box" x="320" y="162" width="104" height="30" rx="4"/>
  <rect class="fig-box" x="442" y="162" width="104" height="30" rx="4"/>
  <rect class="fig-box" x="564" y="162" width="104" height="30" rx="4"/>
  <text class="t-mono" x="250" y="182" text-anchor="middle">fd</text>
  <text class="t-mono" x="372" y="182" text-anchor="middle">fd</text>
  <text class="t-mono" x="494" y="182" text-anchor="middle">fd</text>
  <text class="t-mono" x="616" y="182" text-anchor="middle">fd</text>

  <path class="fig-line fig-line--accent" d="M 302 87 H 311 V 238 H 250 V 250" marker-end="url(#f2-arrow-accent)"/>
  <path class="fig-line fig-line--faint" d="M 302 132 H 311"/>
  <circle class="fig-head--accent" cx="311" cy="132" r="2.5"/>
  <path class="fig-line fig-line--faint" d="M 302 177 H 311"/>
  <circle class="fig-head--accent" cx="311" cy="177" r="2.5"/>
  <path class="fig-line fig-line--accent" d="M 424 87 H 433 V 238 H 372 V 250" marker-end="url(#f2-arrow-accent)"/>
  <path class="fig-line fig-line--faint" d="M 424 132 H 433"/>
  <circle class="fig-head--accent" cx="433" cy="132" r="2.5"/>
  <path class="fig-line fig-line--faint" d="M 424 177 H 433"/>
  <circle class="fig-head--accent" cx="433" cy="177" r="2.5"/>
  <path class="fig-line fig-line--accent" d="M 546 87 H 555 V 238 H 494 V 250" marker-end="url(#f2-arrow-accent)"/>
  <path class="fig-line fig-line--faint" d="M 546 132 H 555"/>
  <circle class="fig-head--accent" cx="555" cy="132" r="2.5"/>
  <path class="fig-line fig-line--faint" d="M 546 177 H 555"/>
  <circle class="fig-head--accent" cx="555" cy="177" r="2.5"/>
  <path class="fig-line fig-line--accent" d="M 668 87 H 677 V 238 H 616 V 250" marker-end="url(#f2-arrow-accent)"/>
  <path class="fig-line fig-line--faint" d="M 668 132 H 677"/>
  <circle class="fig-head--accent" cx="677" cy="132" r="2.5"/>
  <path class="fig-line fig-line--faint" d="M 668 177 H 677"/>
  <circle class="fig-head--accent" cx="677" cy="177" r="2.5"/>

  <rect class="fig-box" x="198" y="256" width="104" height="44" rx="4"/>
  <rect class="fig-box" x="320" y="256" width="104" height="44" rx="4"/>
  <rect class="fig-box" x="442" y="256" width="104" height="44" rx="4"/>
  <rect class="fig-box" x="564" y="256" width="104" height="44" rx="4"/>
  <text class="t-sm" x="250" y="274" text-anchor="middle">ring</text>
  <text class="t-sm" x="250" y="290" text-anchor="middle">CPU 0</text>
  <text class="t-sm" x="372" y="274" text-anchor="middle">ring</text>
  <text class="t-sm" x="372" y="290" text-anchor="middle">CPU 1</text>
  <text class="t-sm" x="494" y="274" text-anchor="middle">ring</text>
  <text class="t-sm" x="494" y="290" text-anchor="middle">CPU 2</text>
  <text class="t-sm" x="616" y="274" text-anchor="middle">ring</text>
  <text class="t-sm" x="616" y="290" text-anchor="middle">CPU 3</text>

  <text class="t-sm" x="380" y="320" text-anchor="middle">The first event opened on a CPU allocates that CPU's ring.</text>
  <text class="t-sm" x="380" y="336" text-anchor="middle">Every other event on the same CPU is pointed at it with PERF_EVENT_IOC_SET_OUTPUT.</text>
</svg>
<figcaption>Events multiply with threads, but buffers do not. Memory is pinned per ring, so Chronon keeps exactly one ring per CPU no matter how many threads the target has.</figcaption>
</figure>

The 48 events do not need 48 buffers.
The first event on each CPU allocates that CPU's ring buffer.
Chronon redirects later events on the same CPU to that buffer with `PERF_EVENT_IOC_SET_OUTPUT`.
Sixteen cores therefore use sixteen rings, regardless of the target's thread count.

The `inherit` flag covers future threads.
When a task with an event creates another task, the new task inherits a copy of that event.
The inherited event uses the same buffer.

Chronon sets `inherit` in one of two ways:

- Without `--subprocesses`, inheritance covers **new threads** of the profiled
  process.
- With `--subprocesses`, it covers **new child processes** as well, which is
  how a whole process tree lands in one recording instead of one output file
  per child.

Some kernels reject thread-only inheritance.
If this configuration fails with `EINVAL`, `ENOSYS`, or `EOPNOTSUPP`, Chronon retries without it.
It then discovers new threads through lifecycle records.

### First things first

Before capture, Chronon records the target's memory mappings.
These identify which files occupy each address range.
Later, symbolization can convert an instruction pointer to a file offset such as an address inside `libssl.so.3`.

Initial setup differs between command launch and PID attachment:

**`chronon run --perf -- <command>`.** Chronon forks a child that waits on a pipe before `execve`.
It opens events for the child's PID with `enable_on_exec`.
Then it releases the pipe.
Events start when the child executes the target program.
The target program does not need a separate suspension.

**`chronon run --perf --pid <pid>`.** An existing target needs a suspension during initial setup.
Chronon uses this sequence:

1. Send `SIGSTOP` (through the target's pidfd when one is available, otherwise
   `kill(2)`), and skip this entirely if the process is already fully stopped.
2. Poll `/proc/<pid>/task` every 5 ms until every thread is in state `T` and the
   thread list is identical across two consecutive reads. A process that never
   settles is abandoned after two seconds.
3. Open the events for every thread on every CPU. They are created disabled, so
   nothing is counted yet.
4. Read `/proc/<pid>/maps` and record the initial module set.
5. Enable every counter, then send `SIGCONT`.

The target remains stopped from steps 2 through 4 to keep the initial snapshot consistent.
No mapping change can occur between the maps read and event setup.
Setup time increases with thread and core counts because it opens one descriptor per pair.
This is the only suspension that Chronon requests during a perf capture.

### Event attributes Chronon uses

| Attribute | Value | Why |
|---|---|---|
| `type` / `config` | `PERF_TYPE_SOFTWARE` / `PERF_COUNT_SW_CPU_CLOCK` | CPU time with consistent user-stack capture |
| `freq` | `--rate`, clamped to the kernel cap | Same sample rate on every machine |
| `sample_type` | `IP`, `TID`, `TIME`, `CALLCHAIN`, `REGS_USER`, `STACK_USER` | Everything needed to unwind offline |
| `exclude_kernel` | `!--kernel` | Kernel frames are opt-out, permission permitting |
| `exclude_callchain_user` | always set | User frames come from DWARF, not from the kernel's walk |
| `clockid` | `CLOCK_MONOTONIC` | One clock for the merge of per-CPU streams |
| `sample_id_all` | set | Non-sample records also carry a tid and a timestamp |
| `inherit` | threads, or children with `--subprocesses` | Follow tasks created after attach |
| `mmap` / `comm` / `task` | set | Learn about `mmap`, `execve`, `fork`, and `exit` |
| `enable_on_exec` | spawned targets only | Start counting exactly at `execve` |
| `wakeup_watermark` | ring capacity ÷ 8 | Wake the reader on bytes, not on record count |

---

## The ring buffer

A CPU-clock timer handler captures samples on the CPU that executes the target thread.
The handler cannot write files, allocate memory, or block.
It appends data to a preallocated buffer shared with the profiler.
Chronon obtains that buffer with `mmap(2)` on a perf event descriptor.
The mapping contains **one metadata page and a power-of-two number of data pages**.

<figure class="chr-fig">
<svg viewBox="0 0 760 480" role="img" aria-labelledby="f3-title f3-desc">
  <title id="f3-title">The layout of a perf ring buffer mapping</title>
  <desc id="f3-desc">The mapping starts with a metadata page holding the head and tail cursors, followed by a power-of-two run of data pages. The data pages form a circle: the kernel appends at the head and Chronon consumes at the tail.</desc>
  <defs>
    <marker id="f3-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
    <marker id="f3-arrow-accent" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head fig-head--accent" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <text class="t-title" x="20" y="26">THE MAPPING</text>
  <rect class="fig-box fig-box--warn" x="20" y="38" width="112" height="52" rx="4"/>
  <rect class="fig-box" x="132" y="38" width="608" height="52" rx="4"/>
  <text class="t-mono" x="76" y="60" text-anchor="middle">page 0</text>
  <text class="t-sm" x="76" y="78" text-anchor="middle">metadata</text>
  <text x="436" y="62" text-anchor="middle">2ⁿ data pages</text>
  <text class="t-sm" x="436" y="80" text-anchor="middle">a power of two, so wrapping is one bitwise AND</text>
  <line class="fig-line fig-line--faint" x1="76" y1="90" x2="76" y2="106"/>
  <text class="t-mono" x="20" y="124">data_head</text>
  <text class="t-sm" x="104" y="124">advanced by the kernel as records are appended</text>
  <text class="t-mono" x="20" y="142">data_tail</text>
  <text class="t-sm" x="104" y="142">advanced by Chronon as records are consumed</text>

  <text class="t-title" x="20" y="180">THE DATA PAGES, SEEN TWO WAYS</text>

  <circle class="fig-box" cx="170" cy="315" r="95"/>
  <circle class="fig-box" cx="170" cy="315" r="62"/>
  <path class="fig-fill" d="M 80.7 347.5 A 95 95 0 0 1 217.5 232.7 L 201 261.3 A 62 62 0 0 0 111.7 336.2 Z"/>
  <path class="fig-line fig-line--accent" d="M 115 219.7 A 110 110 0 0 1 160.4 205.4" marker-end="url(#f3-arrow-accent)"/>
  <text class="t-sm t-accent" x="74" y="194">the kernel fills clockwise</text>
  <line class="fig-line" x1="217.5" y1="232.7" x2="228" y2="214"/>
  <text class="t-mono" x="234" y="211">data_head</text>
  <line class="fig-line" x1="80.7" y1="347.5" x2="58" y2="366"/>
  <text class="t-mono" x="20" y="382">data_tail</text>
  <text class="t-sm" x="170" y="311" text-anchor="middle">unread</text>
  <text class="t-sm" x="170" y="327" text-anchor="middle">records</text>

  <text class="t-sm" x="330" y="232">the same bytes, as Chronon addresses them</text>
  <rect class="fig-fill" x="330" y="280" width="102" height="46"/>
  <rect class="fig-fill" x="636" y="280" width="102" height="46"/>
  <rect class="fig-box" x="330" y="280" width="408" height="46"/>
  <line class="fig-line fig-line--faint" x1="364" y1="280" x2="364" y2="326"/>
  <line class="fig-line fig-line--faint" x1="398" y1="280" x2="398" y2="326"/>
  <line class="fig-line fig-line--faint" x1="432" y1="280" x2="432" y2="326"/>
  <line class="fig-line fig-line--faint" x1="466" y1="280" x2="466" y2="326"/>
  <line class="fig-line fig-line--faint" x1="500" y1="280" x2="500" y2="326"/>
  <line class="fig-line fig-line--faint" x1="534" y1="280" x2="534" y2="326"/>
  <line class="fig-line fig-line--faint" x1="568" y1="280" x2="568" y2="326"/>
  <line class="fig-line fig-line--faint" x1="602" y1="280" x2="602" y2="326"/>
  <line class="fig-line fig-line--faint" x1="636" y1="280" x2="636" y2="326"/>
  <line class="fig-line fig-line--faint" x1="670" y1="280" x2="670" y2="326"/>
  <line class="fig-line fig-line--faint" x1="704" y1="280" x2="704" y2="326"/>
  <path class="fig-head" d="M 426 262 L 438 262 L 432 274 Z"/>
  <text class="t-mono" x="432" y="256" text-anchor="middle">data_head</text>
  <path class="fig-head" d="M 630 262 L 642 262 L 636 274 Z"/>
  <text class="t-mono" x="636" y="256" text-anchor="middle">data_tail</text>
  <path class="fig-line fig-line--dash" d="M 738 330 C 760 372, 308 372, 330 330" marker-end="url(#f3-arrow)"/>
  <text class="t-sm" x="381" y="308" text-anchor="middle">unread</text>
  <text class="t-sm" x="687" y="308" text-anchor="middle">unread</text>
  <text class="t-mono" x="534" y="374" text-anchor="middle">offset = position &amp; (size − 1)</text>

  <text class="t-sm" x="330" y="404">A record that straddles the end is copied into a scratch buffer</text>
  <text class="t-sm" x="330" y="420">so the parser only ever sees contiguous bytes.</text>
  <text class="t-sm" x="330" y="446">Everything between the tail and the head is unread. When the two</text>
  <text class="t-sm" x="330" y="462">meet, the ring is full and the kernel starts dropping samples.</text>
</svg>
<figcaption>The metadata page is the whole protocol: one kernel cursor, one reader cursor, and a power-of-two data area for masked offsets.</figcaption>
</figure>

### The two cursors

The metadata page holds a struct called `perf_event_mmap_page`. Two fields in it
carry the entire producer/consumer protocol:

- **`data_head`** counts bytes produced by the kernel. The kernel writes it and Chronon reads it.

- **`data_tail`** counts bytes consumed by Chronon. Chronon writes it and the kernel reads it.

These counters are absolute positions, not buffer indexes.
They increase as bytes pass through the ring.
A mask converts each position to a byte offset within the data area.
This works because the data area's size is a power of two:

```
offset = position & (data_size - 1)
```

`head - tail` is the unread byte count.
When it reaches the data area's size, the ring is full and the kernel drops new events.

### Memory barriers

The kernel writes record bytes before it updates `data_head`.
Chronon must read that updated head before it reads the associated bytes.
On a CPU with weak memory ordering, a reader can otherwise see the head update before the data.
Memory barriers enforce the required order:

1. Read `data_head` and issue an **acquire** fence before record access.
   This pairs with the kernel's release and makes the associated bytes visible.
2. Issue a full fence before the `data_tail` update.
   The update permits the kernel to overwrite that space, so all reads from it must be complete.

Chronon returns borrowed slices into the live mapping when possible.
A record's bytes must remain valid until every consumer releases it.
Chronon advances the tail after record release, not after parsing.
Consumers can release records out of order.
Chronon combines completed ranges and advances the tail only across a contiguous completed prefix.
A record still in use prevents further tail advancement.

### Wrapping the ring

The kernel appends records without padding.
A record can cross the end of the data area and continue at its start.
That record cannot use one contiguous borrowed slice.
Chronon copies it to aligned temporary memory and parses the copy.
Other records use borrowed memory without this copy.

Some ring buffers avoid wraparound copies with a second mapping of the same pages.
The kernel keeps its internal buffer mapping private, so this reader cannot use that method.

### Sizing the ring

The capacity of the ring is a tunable the profiler can set and has some fun consequences
since memory associated with it is pinned. Chronon sizes each ring to hold **32
samples' worth of stack snapshot**:

```
capacity = max(stack_size, page_size) × 32,   rounded up to a power of two,
                                              floored at 64 KiB
```

Each sample includes user stack bytes for the native unwind.
Chronon requests the maximum supported stack window, close to 64 KiB.
These large records need large rings.
The default per-user budget starts at 516 KiB in `/proc/sys/kernel/perf_event_mlock_kb`.
The kernel scales that budget with the online CPU count.
A request for 2 MiB per CPU is approximately four times that default.

If `mmap` fails, Chronon halves the page count and retries.
It continues down to the smallest ring that can hold one complete record.
A smaller ring increases the risk of lost events, which capture statistics report.
Rings have a 256 MiB per-CPU limit and a shared 1 GiB limit for the capture.

A smaller `--native-stack-size` reduces ring memory proportionally and can resolve a memory-lock failure.

### Waking up

Chronon registers each ring's file descriptor with an event loop.
The wakeup watermark is one eighth of ring capacity.
A 2 MiB ring therefore becomes readable after 256 KiB of unread data, rather than after every sample.
Chronon polls the descriptors with a 100 ms timeout.
That timeout also permits checks for target exit and the requested capture duration.

### When the ring fills up

If Chronon does not drain fast enough, the kernel does the only thing it can:
it drops new samples and counts them. The count comes back in two forms, a
`PERF_RECORD_LOST` record in the stream and a lost counter readable from the
event, and Chronon reads both.

Dropped events do not corrupt a profile. They thin it out, unevenly, because the
busiest CPUs are the ones that fill their rings first. Chronon warns when loss
exceeds one percent of all events and tells you what to do about it: lower
`--rate`, profile fewer processes, or leave the machine some spare capacity.

The ring also contains lifecycle records for mappings, threads, and `execve` calls.
Lost events can therefore include a mapping change.
Chronon counts these batches as *lifecycle gaps*.
It schedules a reconciliation pass against `/proc` to repair the missing state where possible.

---

## What one sample record contains

A `PERF_RECORD_SAMPLE` is a flat record whose configured fields define its layout. Its exact contents
depend on the `sample_type` bitmask requested at open time, and the fields
appear in a fixed order.

<figure class="chr-fig">
<svg viewBox="0 0 760 420" role="img" aria-labelledby="f4-title f4-desc">
  <title id="f4-title">The anatomy of a perf sample record</title>
  <desc id="f4-desc">A sample record contains a header, the instruction pointer, the process and thread ids, a timestamp, a kernel callchain, a copy of the user registers, and a raw copy of the top of the user stack.</desc>

  <text class="t-title" x="30" y="30">PERF_RECORD_SAMPLE</text>

  <rect class="fig-box" x="30" y="42" width="330" height="34" rx="4"/>
  <text class="t-mono" x="46" y="64">type · misc · size</text>
  <text class="t-sm" x="386" y="56">Every record starts this way. The 16-bit size field is</text>
  <text class="t-sm" x="386" y="70">the hard reason a record can never exceed 64 KiB.</text>

  <rect class="fig-box" x="30" y="86" width="330" height="34" rx="4"/>
  <text class="t-mono" x="46" y="108">ip</text>
  <text class="t-sm" x="386" y="107">Where the thread was at the CPU-clock event.</text>

  <rect class="fig-box" x="30" y="130" width="330" height="34" rx="4"/>
  <text class="t-mono" x="46" y="152">pid, tid</text>
  <text class="t-sm" x="386" y="151">Who was interrupted. A sample with no tid is discarded.</text>

  <rect class="fig-box" x="30" y="174" width="330" height="34" rx="4"/>
  <text class="t-mono" x="46" y="196">time</text>
  <text class="t-sm" x="386" y="189">CLOCK_MONOTONIC, the same clock on every CPU,</text>
  <text class="t-sm" x="386" y="203">which is what makes the per-CPU streams mergeable.</text>

  <rect class="fig-box" x="30" y="218" width="330" height="34" rx="4"/>
  <text class="t-mono" x="46" y="240">nr, ips[nr]</text>
  <text class="t-sm" x="386" y="233">The kernel's own stack walk. Chronon asks for the kernel</text>
  <text class="t-sm" x="386" y="247">half only; the user half is excluded at open time.</text>

  <rect class="fig-box fig-box--accent" x="30" y="262" width="330" height="34" rx="4"/>
  <text class="t-mono" x="46" y="284">abi, regs[16+]</text>
  <text class="t-sm" x="386" y="277">The general-purpose registers plus the instruction and</text>
  <text class="t-sm" x="386" y="291">stack pointers, captured at the interrupt.</text>

  <rect class="fig-box fig-box--accent" x="30" y="306" width="330" height="66" rx="4"/>
  <text class="t-mono" x="46" y="328">size, data[size], dyn_size</text>
  <text class="t-sm" x="46" y="348">a verbatim copy of the top of the</text>
  <text class="t-sm" x="46" y="364">user stack, at most 65,528 bytes</text>
  <text class="t-sm" x="386" y="328">The expensive field, and the one that makes offline</text>
  <text class="t-sm" x="386" y="342">unwinding possible. <tspan class="t-mono">dyn_size</tspan> reports how much the</text>
  <text class="t-sm" x="386" y="356">kernel actually managed to copy, which can be less</text>
  <text class="t-sm" x="386" y="370">than requested near the bottom of a small stack.</text>

  <text class="t-sm" x="30" y="400">The two highlighted fields are everything the unwinder needs. Nothing else in the record is used to reconstruct the call chain.</text>
</svg>
<figcaption>The kernel copies user stack memory. Chronon later uses DWARF tables to unwind that copy in the profiler process.</figcaption>
</figure>

The last two fields deserve an explanation, because they are the reason perf
mode produces usable native stacks at all.

### Why the kernel copies raw stack bytes

The interrupt handler cannot take page faults, sleep, or allocate memory.
It cannot parse a library's `.eh_frame` section to locate return addresses.
It therefore cannot do the DWARF unwind that modern user-space stacks need.

`PERF_SAMPLE_STACK_USER` asks the kernel to copy user stack bytes into the record.
The copy starts at the stack pointer and extends toward higher addresses.
`PERF_SAMPLE_REGS_USER` supplies registers from the same interrupt.
Together, they provide the consistent snapshot for a later unwind in the profiler process.

[Native Stack Unwinding](native-unwinding.md#why-we-must-stop-the-target) describes the associated snapshot in `--native` mode.
There, Chronon uses ptrace to stop the thread and copy its state.
In perf mode, the interrupt stops target execution and the kernel copies the state.
Both paths defer the unwind until after target execution resumes.

A perf record has a 16-bit `size` field and cannot exceed 65,535 bytes.
The user stack must fit alongside the other record fields.
The requested stack size must also be a multiple of eight.
Chronon's default request is **65,528 bytes**.

Chronon rounds a smaller `--native-stack-size` up to the next multiple of eight.
It rejects values above 65,528 bytes.
Other record fields can reduce the available space further.
The kernel reports the actual copied stack size in `dyn_size`.

A typical frame occupies tens to hundreds of bytes.
The fixed stack window can truncate deep recursion more often than `--native` capture.
When the unwinder reaches the end of copied memory, Chronon adds a `<stack truncated>` marker.
This identifies the incomplete stack in the output.

---

## Draining the rings in time order

Chronon has *N* rings, one per CPU. Each ring receives records independently. Records
within one ring are in order. Records across rings are not, and a profile
assembled out of order is wrong in ways that are hard to see: a thread appears
to exit before its last sample, an `mmap` lands after the samples that needed it.

The obvious fix, "buffer everything and sort at the end", does not work for a
recording that streams to a live consumer. Chronon uses the incremental merge
that `perf` and samply both use.

<figure class="chr-fig">
<svg viewBox="0 0 760 300" role="img" aria-labelledby="f5-title f5-desc">
  <title id="f5-title">Merging per-CPU rings into a single ordered stream</title>
  <desc id="f5-desc">Each CPU ring holds timestamped records. A round-robin merge holds each record until every ring has been read past it, then releases records in timestamp order.</desc>
  <defs>
    <marker id="f5-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <rect class="fig-box" x="24" y="36" width="188" height="52" rx="6"/>
  <text class="t-sm" x="40" y="58">CPU 0 ring</text>
  <text class="t-mono" x="40" y="78">12 · 19 · 31</text>
  <rect class="fig-box" x="24" y="104" width="188" height="52" rx="6"/>
  <text class="t-sm" x="40" y="126">CPU 1 ring</text>
  <text class="t-mono" x="40" y="146">15 · 22</text>
  <rect class="fig-box" x="24" y="172" width="188" height="52" rx="6"/>
  <text class="t-sm" x="40" y="194">CPU 2 ring</text>
  <text class="t-mono" x="40" y="214">9 · 25</text>

  <line class="fig-line" x1="212" y1="62" x2="286" y2="110" marker-end="url(#f5-arrow)"/>
  <line class="fig-line" x1="212" y1="130" x2="286" y2="130" marker-end="url(#f5-arrow)"/>
  <line class="fig-line" x1="212" y1="198" x2="286" y2="150" marker-end="url(#f5-arrow)"/>

  <rect class="fig-box fig-box--accent" x="290" y="88" width="150" height="84" rx="6"/>
  <text x="365" y="120" text-anchor="middle">merge</text>
  <text class="t-sm" x="365" y="140" text-anchor="middle">min-heap over</text>
  <text class="t-sm" x="365" y="156" text-anchor="middle">timestamps</text>

  <line class="fig-line" x1="440" y1="130" x2="496" y2="130" marker-end="url(#f5-arrow)"/>

  <line class="fig-line" x1="504" y1="130" x2="736" y2="130" marker-end="url(#f5-arrow)"/>
  <line class="fig-line fig-line--faint" x1="510" y1="124" x2="510" y2="136"/>
  <line class="fig-line fig-line--faint" x1="546" y1="124" x2="546" y2="136"/>
  <line class="fig-line fig-line--faint" x1="582" y1="124" x2="582" y2="136"/>
  <line class="fig-line fig-line--faint" x1="618" y1="124" x2="618" y2="136"/>
  <line class="fig-line fig-line--faint" x1="654" y1="124" x2="654" y2="136"/>
  <line class="fig-line fig-line--faint" x1="690" y1="124" x2="690" y2="136"/>
  <line class="fig-line fig-line--faint" x1="726" y1="124" x2="726" y2="136"/>
  <text class="t-mono" x="510" y="114" text-anchor="middle">9</text>
  <text class="t-mono" x="546" y="114" text-anchor="middle">12</text>
  <text class="t-mono" x="582" y="114" text-anchor="middle">15</text>
  <text class="t-mono" x="618" y="114" text-anchor="middle">19</text>
  <text class="t-mono" x="654" y="114" text-anchor="middle">22</text>
  <text class="t-mono" x="690" y="114" text-anchor="middle">25</text>
  <text class="t-mono" x="726" y="114" text-anchor="middle">31</text>
  <text class="t-sm" x="618" y="158" text-anchor="middle">one ordered stream</text>

  <text class="t-sm" x="24" y="262">A record is released only once every ring has been read past it. Timestamp 9 cannot be emitted while CPU 0 is unread,</text>
  <text class="t-sm" x="24" y="278">because CPU 0 might still be holding a record from timestamp 5.</text>
</svg>
<figcaption>Ordering comes from a hold-back rule. The merge retains records until no unread ring can supply an earlier record.</figcaption>
</figure>

Chronon visits rings in a fixed round-robin order and inserts records into a min-heap ordered by timestamp.
It retains each record until every ring completes a visit after that record's insertion.
This prevents release before another ring supplies an earlier record.
The eligible record at the top of the heap is then the earliest record available for release.

Records with equal timestamps retain their insertion order.
If a ring fails to decode during a round, Chronon aborts the round.
It retries before any partial results from that round become eligible for release.

---

## Unwinding in Chronon's process

Each released sample arrives as a register set and a blob of stack bytes. The call-chain unwind uses the pipeline documented in
[Native Stack Unwinding](native-unwinding.md#unwinding-reconstructing-the-call-chain).

<figure class="chr-fig">
<svg viewBox="0 0 760 340" role="img" aria-labelledby="f6-title f6-desc">
  <title id="f6-title">Turning registers and a stack copy into frames</title>
  <desc id="f6-desc">The unwinder reads the copied stack window as if it were the target's memory, walking DWARF unwind rules from the instruction pointer. Anything past the copied window cannot be reached and produces a truncation marker.</desc>
  <defs>
    <marker id="f6-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <text class="t-title" x="30" y="28">FROM THE RECORD</text>

  <rect class="fig-box fig-box--accent" x="30" y="42" width="150" height="52" rx="6"/>
  <text class="t-sm" x="105" y="64" text-anchor="middle">user registers</text>
  <text class="t-mono" x="105" y="82" text-anchor="middle">RIP RSP RBP …</text>

  <text class="t-sm" x="30" y="122">stack copy</text>
  <rect class="fig-box fig-box--accent" x="30" y="132" width="150" height="118" rx="4"/>
  <text class="t-sm" x="105" y="158" text-anchor="middle">RSP, low address</text>
  <line class="fig-line fig-line--faint" x1="30" y1="168" x2="180" y2="168"/>
  <line class="fig-line fig-line--faint" x1="30" y1="196" x2="180" y2="196"/>
  <line class="fig-line fig-line--faint" x1="30" y1="224" x2="180" y2="224"/>
  <text class="t-sm" x="105" y="186" text-anchor="middle">return address</text>
  <text class="t-sm" x="105" y="214" text-anchor="middle">return address</text>
  <text class="t-sm" x="105" y="242" text-anchor="middle">return address</text>
  <line class="fig-line fig-line--dash" x1="20" y1="250" x2="190" y2="250"/>
  <text class="t-sm t-warn" x="105" y="268" text-anchor="middle">65,528 bytes</text>
  <rect class="fig-box fig-box--muted" x="30" y="276" width="150" height="42" rx="4"/>
  <text class="t-sm" x="105" y="302" text-anchor="middle">never copied</text>

  <line class="fig-line" x1="180" y1="68" x2="266" y2="128" marker-end="url(#f6-arrow)"/>
  <line class="fig-line" x1="180" y1="190" x2="266" y2="170" marker-end="url(#f6-arrow)"/>

  <rect class="fig-box" x="270" y="112" width="176" height="94" rx="6"/>
  <text x="358" y="140" text-anchor="middle">unwinder</text>
  <text class="t-sm" x="358" y="160" text-anchor="middle">.eh_frame rules,</text>
  <text class="t-sm" x="358" y="176" text-anchor="middle">frame pointers as</text>
  <text class="t-sm" x="358" y="192" text-anchor="middle">the fallback</text>
  <path class="fig-line fig-line--dash" d="M 286 206 C 270 234, 430 234, 430 208" marker-end="url(#f6-arrow)"/>
  <text class="t-sm" x="358" y="248" text-anchor="middle">repeat until no rule matches</text>

  <line class="fig-line" x1="446" y1="159" x2="512" y2="159" marker-end="url(#f6-arrow)"/>

  <text class="t-title" x="520" y="28">TO A CALL CHAIN</text>
  <rect class="fig-box" x="520" y="42" width="216" height="30" rx="4"/>
  <text class="t-mono" x="534" y="62">read</text>
  <rect class="fig-box" x="520" y="78" width="216" height="30" rx="4"/>
  <text class="t-mono" x="534" y="98">_io_read_impl</text>
  <rect class="fig-box" x="520" y="114" width="216" height="30" rx="4"/>
  <text class="t-mono" x="534" y="134">_PyEval_EvalFrameDefault</text>
  <rect class="fig-box" x="520" y="150" width="216" height="30" rx="4"/>
  <text class="t-mono" x="534" y="170">PyObject_Vectorcall</text>
  <rect class="fig-box" x="520" y="186" width="216" height="30" rx="4"/>
  <text class="t-mono" x="534" y="206">pymain_run_python</text>
  <rect class="fig-box fig-box--warn" x="520" y="222" width="216" height="30" rx="4"/>
  <text class="t-mono t-warn" x="534" y="242">&lt;stack truncated&gt;</text>
  <text class="t-sm" x="520" y="266">appended when the walk runs off the</text>
  <text class="t-sm" x="520" y="282">end of the copied window, so a short</text>
  <text class="t-sm" x="520" y="298">stack is never mistaken for a full one</text>
</svg>
<figcaption>The unwinder never touches the target. It reads the copied window as if it were the stack, which is why anything below the window simply does not exist.</figcaption>
</figure>

The walk itself is the framehop DWARF unwinder, the same one `--native` uses.
The difference is the memory it reads. Instead of a stack snapshot Chronon
copied itself, the "memory" is the record's stack blob, addressed relative to
the sampled stack pointer:

```
index = (address - sample_rsp) / 8
```

A read outside the copied window fails and ends the unwind with a truncation marker.
Chronon counts DWARF-to-frame-pointer fallback steps by reason.
It also counts unwind failures.
The fallback and error tables in `--show-stats` report these counts.

### Kernel frames and user frames

Kernel frames and user frames come from different places in the same record, on
purpose.

For **kernel** frames, Chronon uses the kernel prefix of `PERF_SAMPLE_CALLCHAIN` directly.
The kernel knows its code layout and uses frame pointers for its callchain walk.
That walk occurs in the interrupt handler.

For **user** frames, the kernel's callchain is close to useless, because in the
handler it can only follow frame pointers, which most release builds omit.
Chronon sets `exclude_callchain_user` to omit that part of the kernel callchain, and unwinds from the registers and the stack copy instead. Any user
callchain frames that arrive anyway are dropped and counted as
`ignored_user_callchain_frames`.

The two halves are then concatenated, kernel frames first (they are the
innermost, closest to the interrupt), then the DWARF-unwound user frames beneath
them.

---

## Where the Python frames come from

Perf samples contain machine addresses.
The default engine reads CPython frame objects to identify Python functions.
The perf engine obtains those names from perf maps.
Separate JIT registry discovery can read target memory for generated symbols and unwind data.

CPython supplies an alternative through perf support, available since Python 3.12.
It uses generated trampolines to identify Python functions in native stacks.

### The trampoline

With perf support, CPython allocates a small machine-code **trampoline** for each code object it executes.
The trampoline occupies a distinct range in an anonymous executable mapping.
CPython calls its evaluation loop through that trampoline.
The trampoline's address lets the profiler associate a native stack with one Python function.

CPython writes the range to `/tmp/perf-<pid>.map`:

```
7f2a1c3b0000 40 py::process_data:/app/worker.py
```

The format predates Python by years. It is the convention JITs use to tell
`perf` about code they generated at runtime: start address in hex, length in
hex, and a name. The `py::` prefix and the `function:file` shape are CPython's
addition.

<figure class="chr-fig">
<svg viewBox="0 0 760 300" role="img" aria-labelledby="f7-title f7-desc">
  <title id="f7-title">How a sampled address becomes a Python function name</title>
  <desc id="f7-desc">CPython allocates one trampoline per code object in an anonymous executable mapping and describes each one in a perf map file. A sampled address inside a trampoline is looked up in that file and becomes a Python frame.</desc>
  <defs>
    <marker id="f7-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <rect class="fig-panel" x="16" y="34" width="262" height="230" rx="8"/>
  <text class="t-title" x="32" y="26">TARGET PROCESS</text>
  <text class="t-sm" x="32" y="58">anonymous executable mapping</text>
  <rect class="fig-box" x="32" y="68" width="230" height="176" rx="6"/>
  <rect class="fig-box fig-box--accent" x="46" y="84" width="202" height="42" rx="4"/>
  <text class="t-mono" x="60" y="102">7f2a1c3b0000</text>
  <text class="t-sm" x="60" y="118">trampoline for process_data</text>
  <rect class="fig-box" x="46" y="136" width="202" height="42" rx="4"/>
  <text class="t-mono" x="60" y="154">7f2a1c3b0040</text>
  <text class="t-sm" x="60" y="170">trampoline for parse_row</text>
  <rect class="fig-box" x="46" y="188" width="202" height="42" rx="4"/>
  <text class="t-mono" x="60" y="206">7f2a1c3b0080</text>
  <text class="t-sm" x="60" y="222">trampoline for main</text>

  <text class="t-sm" x="16" y="284">one stub per code object</text>

  <rect class="fig-panel" x="300" y="34" width="256" height="182" rx="8"/>
  <text class="t-title" x="316" y="26">/tmp/perf-&lt;pid&gt;.map</text>
  <text class="t-mono" x="316" y="66">7f2a1c3b0000 40</text>
  <text class="t-mono" x="316" y="84">py::process_data:/app/worker.py</text>
  <text class="t-mono" x="316" y="112">7f2a1c3b0040 40</text>
  <text class="t-mono" x="316" y="130">py::parse_row:/app/worker.py</text>
  <text class="t-mono" x="316" y="158">7f2a1c3b0080 40</text>
  <text class="t-mono" x="316" y="176">py::main:/app/worker.py</text>
  <text class="t-sm" x="316" y="204">written by the interpreter, read by Chronon</text>

  <line class="fig-line" x1="262" y1="105" x2="296" y2="105" marker-end="url(#f7-arrow)"/>
  <line class="fig-line" x1="556" y1="105" x2="596" y2="105" marker-end="url(#f7-arrow)"/>

  <rect class="fig-box fig-box--accent" x="600" y="70" width="146" height="70" rx="6"/>
  <text class="t-sm" x="673" y="94" text-anchor="middle">Python frame</text>
  <text class="t-mono" x="673" y="114" text-anchor="middle">process_data</text>
  <text class="t-mono" x="673" y="130" text-anchor="middle">worker.py</text>

  <text class="t-sm" x="300" y="248">A sampled address of 0x7f2a1c3b0012 falls inside the first range,</text>
  <text class="t-sm" x="300" y="264">so the frame is that Python function rather than an unnamed</text>
  <text class="t-sm" x="300" y="280">offset into an anonymous mapping.</text>
</svg>
<figcaption>CPython appends function names and address ranges to a plain-text perf map as it executes code.</figcaption>
</figure>

### Reading it back

For an address in an anonymous mapping, Chronon consults that process's perf map.
Anonymous names include `//anon`, `[anon:…]`, and `[heap]`.
Chronon sorts entries by start address and uses a binary search for the sampled address.
A `py::` prefix identifies a Python frame with a function name and file.
Other names produce native frames.

The interpreter appends entries when it executes new code objects.
Chronon rereads the file when its size or timestamp changes.
New entries apply to later samples.

### Turning it on

Python perf support is off by default because trampolines cost a little on every
call. It is enabled with `-X perf` or `PYTHONPERFSUPPORT=1`, and the two entry
points differ:

- **Spawning** (`chronon run --perf -- python app.py`) sets
  `PYTHONPERFSUPPORT=1` in the child's environment. Nothing else is needed.
- **Attaching** (`chronon run --perf --pid 1234`) cannot change the environment
  of an active process. If the target was not started with perf
  support, the perf map does not exist, and Chronon cannot recover Python frames.

Chronon checks for `/tmp/perf-<pid>.map` at attach time when the target looks
like Python, and warns if it is missing. Recording still proceeds: the native
and kernel frames are perfectly good, you just get `_PyEval_EvalFrameDefault`
where you wanted `process_data`.

!!! warning "Trampolines are installed lazily"
    A code object receives a trampoline on its first execution with perf support.
    Functions that execute before that point can retain direct evaluation-loop calls and lack named trampoline frames.
    Enable perf support before the target program starts.

Chronon filters samples with at most three frames when the stack includes the interpreter's trampoline entry symbol.
These samples occur inside the trampoline before frame setup completes.
They attribute cost to the stub instead of the target function.
The `filtered_stack_samples` counter reports them.

### Cleaning up

The interpreter does not remove its perf maps from `/tmp`.
For targets it starts, Chronon records each map's device, inode, size, and timestamps.
After target exit, it removes only files that retain that identity.
It leaves a replaced file intact if another process reused the PID.

---

## Tracking a changing process

Chronon also requests lifecycle records.
They track library loads, new threads, and address-space replacement through `execve`.

| Record | What it means | What Chronon does |
|---|---|---|
| `PERF_RECORD_MMAP2` | A file was mapped into a process | Add it to that process's module table so later addresses resolve |
| `PERF_RECORD_COMM` | A task was renamed, usually by `execve` | Treat a confirmed exec as an epoch boundary and retire every module |
| `PERF_RECORD_FORK` | A thread or process was created | Track the new thread, or clone the parent's module table for a new child |
| `PERF_RECORD_EXIT` | A task exited | Retire the thread. Retire the process only once `/proc` or a pidfd confirms the group is gone |
| `PERF_RECORD_LOST` | The kernel dropped events | Count the loss and schedule a reconciliation sweep |

Two of these are subtler than they look.

**Exec replaces the address space.** The process keeps its PID after `execve`, but previous module mappings no longer apply.
Chronon retires those modules and uses later `MMAP2` records to rebuild the mapping table.
It avoids a `/proc/<pid>/maps` read at that point, which can introduce mappings before their exec record in the stream.
A `COMM` record without an exec flag counts as exec only if the executable's device and inode changed.

**Leader exit does not imply process exit.** A leader can call `pthread_exit` while sibling threads continue.
Its `EXIT` record has `pid == tid`.
Chronon retires that thread but waits for a pidfd or `/proc` confirmation before it removes the process.

A lost record can leave a mapping absent from Chronon's table.
If an instruction pointer falls outside all known process mappings, Chronon rereads `/proc/<pid>/maps` for that page.
It registers any new mappings it finds.
A once-per-page limit prevents repeated reads for addresses that remain unresolved, such as JIT regions or deleted files.

---

## The spool file

Symbol resolution can require ELF files, DWARF data, local debug files, or debuginfod downloads.
If the ring reader does this work, it cannot drain records during that time.
The kernel can then lose samples.
Chronon moves symbol resolution to a separate output thread.

So perf mode splits the work across two threads with a file between them.

<figure class="chr-fig">
<svg viewBox="0 0 760 250" role="img" aria-labelledby="f8-title f8-desc">
  <title id="f8-title">The recorder thread and the output thread, separated by a spool file</title>
  <desc id="f8-desc">One thread drains the rings, unwinds, and appends interned records to a spool file. A second thread tails that file, symbolizes, and feeds the output collectors, punching holes in the file as it goes.</desc>
  <defs>
    <marker id="f8-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <rect class="fig-panel" x="14" y="22" width="358" height="118" rx="8"/>
  <text class="t-title" x="30" y="46">RECORDER THREAD</text>
  <text class="t-sm" x="30" y="70">drain rings → merge by time → unwind →</text>
  <text class="t-sm" x="30" y="88">intern frames, stacks, threads → append</text>
  <text class="t-sm" x="30" y="118">must never block, or the kernel drops samples</text>

  <rect class="fig-panel" x="388" y="22" width="358" height="118" rx="8"/>
  <text class="t-title" x="404" y="46">OUTPUT THREAD</text>
  <text class="t-sm" x="404" y="70">tail the file → symbolize → convert →</text>
  <text class="t-sm" x="404" y="88">write the profile, stream to Pyroscope</text>
  <text class="t-sm" x="404" y="118">may block on disk, on debuginfod, on anything</text>

  <rect class="fig-box fig-box--accent" x="216" y="168" width="328" height="46" rx="6"/>
  <text x="380" y="188" text-anchor="middle">spool file</text>
  <text class="t-sm" x="380" y="205" text-anchor="middle">append-only, interned, mmapped by the reader</text>

  <line class="fig-line" x1="192" y1="140" x2="272" y2="164" marker-end="url(#f8-arrow)"/>
  <line class="fig-line" x1="488" y1="164" x2="568" y2="140" marker-end="url(#f8-arrow)"/>
  <text class="t-sm" x="150" y="162">writes</text>
  <text class="t-sm" x="576" y="162">reads</text>

  <text class="t-sm" x="14" y="240">Consumed bytes are punched out of the file with FALLOC_FL_PUNCH_HOLE, so a long recording does not grow on disk.</text>
</svg>
<figcaption>The spool buffers records while symbol resolution is slow. The output thread processes those records later.</figcaption>
</figure>

The **recorder thread** drains rings, orders records by time, unwinds samples, and writes a compact binary spool.
It interns frames, stacks, threads, and modules.
A repeated stack therefore needs only integer references instead of another address list.
This path does not read symbol files.

The **output thread** memory-maps the spool and decodes new records.
It retries an incomplete final record after the writer appends more data.
It resolves symbols, converts frames, and supplies collectors for SVG, binary, or Pyroscope output.
Two bounded caches map resolved stacks to collector stack IDs and frames to converted frames.
Each cache clears when it reaches its limit.

The spool is a disposable temporary file.
After each consumed batch, the reader releases its storage with `fallocate(FALLOC_FL_PUNCH_HOLE)`.
The file retains its logical length but no longer occupies those disk blocks.
This limits storage use during long captures.
A disposable spool cannot replay data from the start after those blocks are released.

### Interrupting a recording

The split makes Ctrl-C mean two things, and both are useful:

- The **first** interrupt stops capture and closes the recorder's events.
  The output thread consumes the remaining spool data to complete the profile.

- A **second** interrupt also cancels that drain.
  Chronon writes no output and leaves any existing destination file intact.

Chronon writes no profile if capture fails or no samples reach the output.
It removes stale output from a previous run so that it cannot appear to be the new result.

---

## Kernel frames

`--kernel` is on by default. When it is set, `exclude_kernel` is cleared and the
kernel prefix of each callchain arrives with the sample.

Kernel symbol resolution uses one kernel address space rather than per-process ELF mappings.
KASLR randomizes that address space at boot.
Chronon first reads `/proc/kallsyms`, whose addresses already reflect the current KASLR offset.

If permissions or `kptr_restrict` prevent useful kallsyms reads, Chronon tries `System.map`.
It adjusts those symbols against known kernel code addresses.
Unresolved frames appear as `[kernel]` with the raw address.
The profile still shows their CPU cost.

Permission failures here are common and are handled separately from a total
failure to profile. If the kernel refuses to open events with kernel frames
enabled, Chronon retries with `exclude_kernel` set and prints a warning naming
the current `perf_event_paranoid` value. You get a user-space profile instead of
no profile.

| `perf_event_paranoid` | What is allowed |
|---|---|
| `3` | Nothing, on kernels carrying the Debian/Android patch |
| `2` | User-space measurements only, no kernel frames |
| `1` | User-space plus kernel frames |
| `0` | Also raw tracepoint access |
| `-1` | No restrictions |

The `CAP_PERFMON` capability grants the same access without a global sysctl change, and is the better choice on a shared machine.

!!! tip "Permission errors are not always about paranoia"
    A denial at the `mmap` step rather than the open step is a memory-lock
    problem, not a paranoia problem. Chronon says so in the error, because the
    fix is different: raise `kernel.perf_event_mlock_kb` or lower
    `--native-stack-size` instead of a lower `perf_event_paranoid` value.

---

## Reading the statistics

`--show-stats` prints what the recording actually did, which is the fastest way
to tell a thin profile from a broken one.

| Counter | Meaning | What a large value suggests |
|---|---|---|
| `Perf events` | Sample records the recorder saw | The raw supply from the kernel |
| `Decoded samples` | Records that became a stack in the spool | The gap from the line above is per-sample failure |
| `Output samples` | Samples that reached a collector | The gap from the line above indicates filtered samples |
| `Kernel lost events` | Samples the kernel dropped | Draining is too slow. Lower `--rate` |
| `Missing PID/TID samples` | Records with no owner | Rare. Usually a very short-lived task |
| `Idle TID samples` | Samples attributed to the idle task | Normal in small numbers with kernel frames on |
| `Empty stack samples` | Stacks that unwound to nothing | Registers or stack bytes were unusable |
| `Truncated stack markers` | Stacks that ran off the copied window | Deep stacks exceed the copied window, at most 65,528 bytes |
| `Ignored user callchain frames` | Kernel-walked user frames, discarded | Expected. Chronon unwinds these itself |
| `Chronon filtered bad stacks` | Trampoline-only stacks removed | Expected in small numbers with Python perf support |
| `Successful frame-pointer fallback steps` | Unwind steps DWARF could not do | Modules without usable `.eh_frame` |

A bar chart groups sample errors by kind.
These include missing registers, empty or insufficient stack copies, and framehop unwind failures.
Unwind failures include no progress, null return addresses, backward frame pointers, and arithmetic overflow.
A high truncation count together with many insufficient stack copies points to the same window limit.

---

## Differences from the default engine

Perf mode cannot supply every feature of the default engine.
Use the default engine when you need those features.

| Capability | Default engine | `--perf` |
|---|---|---|
| Wall-clock, CPU, GIL, and exception modes | Yes | CPU time only |
| Idle and blocked threads | Visible | Invisible |
| Per-thread GIL, GC, and CPU status flags | Yes | Every sample is on-CPU by construction |
| Local variable inspection (`--locals`) | Yes | No. There is no read of target memory to inspect |
| `--blocking` consistency control | Yes | Not applicable. Samples are already atomic |
| Python frames without cooperation | Yes | Requires `-X perf` in the target |
| Kernel frames | No | Yes, with permission |
| Whole process trees in one file | One file per child | One recording |
| Works on macOS | Yes | Linux only |

A perf sample captures the interrupted thread's state before that thread resumes.
The thread cannot change its stack between the register and stack copies.
This avoids the inconsistent reads described in [Blocking vs Non-blocking](blocking-mode.md).
Perf mode therefore does not need `--blocking`.

---

## Compared with `perf record`

`chronon run --perf` and `perf record --call-graph dwarf` drive the same kernel
machinery: the same events, the same per-CPU rings, the same 64 KiB stack
copies, the same `/tmp/perf-<pid>.map`. They differ in when the unwind happens.
`perf record` writes the raw stack copies to `perf.data` and unwinds later, in
`perf report` or `perf script`. Chronon unwinds during capture and never writes
a stack copy anywhere.

<figure class="chr-fig">
<svg viewBox="0 0 760 320" role="img" aria-labelledby="f9-title f9-desc">
  <title id="f9-title">Where perf record and Chronon's perf mode diverge</title>
  <desc id="f9-desc">Both tools capture identically up to the per-CPU rings. perf record writes raw stack copies to perf.data and unwinds later in perf report. Chronon unwinds during capture and writes resolved stacks to a spool it reclaims as it goes.</desc>
  <defs>
    <marker id="f9-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path class="fig-head" d="M0 0 L10 5 L0 10 Z"/>
    </marker>
  </defs>

  <rect class="fig-panel" x="10" y="12" width="740" height="130" rx="10"/>
  <text class="t-title" x="30" y="36">perf record</text>
  <rect class="fig-box" x="24" y="52" width="160" height="56" rx="6"/>
  <text x="104" y="76" text-anchor="middle">per-CPU rings</text>
  <text class="t-sm" x="104" y="94" text-anchor="middle">same events, same mmap</text>
  <rect class="fig-box fig-box--warn" x="208" y="52" width="160" height="56" rx="6"/>
  <text x="288" y="76" text-anchor="middle">perf.data</text>
  <text class="t-sm" x="288" y="94" text-anchor="middle">raw stack copies</text>
  <rect class="fig-box" x="392" y="52" width="160" height="56" rx="6"/>
  <text x="472" y="76" text-anchor="middle">perf report</text>
  <text class="t-sm" x="472" y="94" text-anchor="middle">unwinds offline</text>
  <rect class="fig-box" x="576" y="52" width="160" height="56" rx="6"/>
  <text x="656" y="76" text-anchor="middle">TUI, perf script</text>
  <text class="t-sm" x="656" y="94" text-anchor="middle">then your own tooling</text>
  <line class="fig-line" x1="186" y1="80" x2="204" y2="80" marker-end="url(#f9-arrow)"/>
  <line class="fig-line" x1="370" y1="80" x2="388" y2="80" marker-end="url(#f9-arrow)"/>
  <line class="fig-line" x1="554" y1="80" x2="572" y2="80" marker-end="url(#f9-arrow)"/>
  <text class="t-sm" x="380" y="128" text-anchor="middle">a separate run, once the recording is over</text>

  <rect class="fig-panel" x="10" y="158" width="740" height="130" rx="10"/>
  <text class="t-title" x="30" y="182">chronon run --perf</text>
  <rect class="fig-box" x="24" y="198" width="160" height="56" rx="6"/>
  <text x="104" y="222" text-anchor="middle">per-CPU rings</text>
  <text class="t-sm" x="104" y="240" text-anchor="middle">same events, same mmap</text>
  <rect class="fig-box fig-box--accent" x="208" y="198" width="160" height="56" rx="6"/>
  <text x="288" y="222" text-anchor="middle">unwind now</text>
  <text class="t-sm" x="288" y="240" text-anchor="middle">on the recorder thread</text>
  <rect class="fig-box" x="392" y="198" width="160" height="56" rx="6"/>
  <text x="472" y="222" text-anchor="middle">spool file</text>
  <text class="t-sm" x="472" y="240" text-anchor="middle">resolved stacks, reclaimed</text>
  <rect class="fig-box" x="576" y="198" width="160" height="56" rx="6"/>
  <text x="656" y="222" text-anchor="middle">profile output</text>
  <text class="t-sm" x="656" y="240" text-anchor="middle">written as you record</text>
  <line class="fig-line" x1="186" y1="226" x2="204" y2="226" marker-end="url(#f9-arrow)"/>
  <line class="fig-line" x1="370" y1="226" x2="388" y2="226" marker-end="url(#f9-arrow)"/>
  <line class="fig-line" x1="554" y1="226" x2="572" y2="226" marker-end="url(#f9-arrow)"/>
  <text class="t-sm" x="380" y="274" text-anchor="middle">all of it inside the one recording</text>

  <line class="fig-line fig-line--faint fig-line--dash" x1="196" y1="44" x2="196" y2="290"/>
  <text class="t-sm" x="196" y="310" text-anchor="middle">identical up to here</text>
</svg>
<figcaption>The split is about when the unwind happens. A deferred unwind reduces capture work and retains raw data for later analysis. An unwind during capture avoids stored stack copies.</figcaption>
</figure>

A deferred unwind reduces work during capture and permits later analysis, but stores more data.
This comparison uses CPython 3.14 with approximately 50-frame stacks on a 32-core x86-64 machine.
Both tools collect approximately 50,000 samples over 10 seconds at 4,999 Hz, with 64 KiB stack windows:

| | `perf record` | `chronon run --perf` |
|---|---|---|
| Time to a finished profile | 11.7 s recording, then 1.9 s in `perf script` | 10.2 s, with nothing left to post-process |
| Bytes written | 3.3 GB of `perf.data` | 620 KB of output, and a spool reclaimed as it is read |
| Peak memory | 3.3 GB | 231 MB |

In this comparison, `perf script` resolved approximately 26,000 samples per second.
Chronon captured and resolved approximately 23,000 samples per second.
Chronon pays that unwind cost during capture and does not store a raw stack copy on disk.

!!! tip "Match the ring size when you compare"
    `perf record` defaults to a 512 KiB ring per CPU. Chronon uses 2 MiB.
    At 4,999 Hz with DWARF stacks, that smaller ring lost the main executable's `MMAP2` record in this comparison.
    The interpreter frames then appeared as `[unknown]`.
    `perf record -m 512` supplied sufficient ring space.
    The [lifecycle gap](#when-the-ring-fills-up) counters identify this class of loss.

### When to reach for `perf` instead

Chronon's perf mode shows CPU time across Python functions, C extensions, and kernel code.
The system `perf` tool supports broader analysis.
Use it for machine-wide capture, other event types, instruction analysis with `perf annotate`, or retained `perf.data` files.
Other event types include cycles, cache misses, page faults, scheduler tracepoints, and branch records.

Use Chronon's perf mode for integrated Python and native stacks, direct output to profile viewers, or live uploads.
It also reduces stored data for long captures compared with deferred stack snapshots in `perf.data`.

---

## Summary

```mermaid
flowchart TD
    A["Open CPU-clock events<br/>(one per thread × CPU)"] --> B["Thread executes on a CPU"]
    B --> C{"CPU-clock sample event"}
    C --> D["Interrupt: capture ip, tid, time,<br/>kernel callchain, user registers,<br/>and a 64 KiB stack copy"]
    D --> E["Append to that CPU's ring buffer"]
    E --> F["Chronon polls the rings<br/>and drains past the watermark"]
    F --> G["Merge per-CPU streams<br/>into one time-ordered stream"]
    G --> H["Unwind the stack copy<br/>with DWARF rules"]
    H --> I["Append interned records<br/>to the spool file"]
    I --> J["Output thread tails the spool"]
    J --> K["Symbolize: ELF and DWARF,<br/>kallsyms, /tmp/perf-&lt;pid&gt;.map"]
    K --> L["Convert to hybrid frames"]
    L --> M["Write the profile,<br/>stream to Pyroscope"]
```

### Where each piece of a frame comes from

| Frame kind | Source | Requirement |
|---|---|---|
| Python | `/tmp/perf-<pid>.map`, written by the interpreter | `-X perf` or `PYTHONPERFSUPPORT=1` in the target |
| Native user | DWARF unwind of the copied stack, symbolized from ELF and debug files | Nothing. `.eh_frame` is almost always present |
| JIT | GDB JIT registrations and generated ELF symbols, or non-`py::` perf-map entries | The runtime publishes supported JIT metadata |
| Kernel | The kernel's own callchain, symbolized from kallsyms | `--kernel` and enough permission |
| `<stack truncated>` | The unwinder ran off the copied window | Raise `--native-stack-size`, up to 65,528 bytes |

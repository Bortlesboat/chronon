# Sampling with `--perf`

Chronon by default will try to gather native information from the application
by stopping it and reading its memory. This works quite well but unfortunately
it has a bit of overhead especially at high frequencies.

That's where the `--perf` option comes around. In this mode it is the kernel that
takes the samples from the process instead of Chronon reading directly from the
process memory.

This may seem like a small detail but the consequences of this are much much bigger
than they sound at face value. One of the consequences for example is that since it is
the kernel the one taking the samples, Chronon can only measure CPU time because the
kernel only takes samples when the CPU is running the target program. On the other hand
Chronon can now access kernel stacks as well as userspace stacks. There is of course a
nontrivial complexity that comes into place since reading kernel information
is normally behind a bunch of permissions, performance budgets and other controls.

This page explains everything required to understand how Chronon `--perf` works, from
`perf_event_open(2)` and all the data structures associated with that syscall to the
shared ring buffer and how the Python integration works.

!!! note "Scope"
    Perf mode is Linux only, and `chronon run --perf` selects a whole
    different capture engine rather than tuning the ordinary sampler. The
    options that shape Chronon's own sampler (`--mode`, `--blocking`,
    `--native`, and the rest) are rejected in perf mode; see
    [CLI Reference](../guide/cli-reference.md#stack-options) for the full list.

---

### How perf mode works

Perf mode is fundamentally based on the `perf_event_open(2)` system call. Using
this syscall, Chronon asks the kernel for a set of *performance events* that are
taken from the target. All these events are delivered by the kernel so Chronon
doesn't need to get most of them by hand. It's essentially a push model.
Essentially the kernel counts how many CPU cycles the application under
profiling runs and every time they reach a given high watermark the kernel
records some information from the application (essentially the registers and a
bit of the stack) and appends a record to a ring buffer that Chronon has mapped
in its own address space. The profiling loop that Chronon runs then just waits
for the buffer to fill past a given marker, drains whatever is there and
processes it.

<figure class="chr-fig">
<svg viewBox="0 0 760 300" role="img" aria-labelledby="f1-title f1-desc">
  <title id="f1-title">Pull sampling compared with push sampling</title>
  <desc id="f1-desc">In the default engine Chronon reads the target's memory on its own schedule. In perf mode a CPU counter overflow makes the kernel write a record into a shared ring buffer, which Chronon later drains.</desc>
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
  <text class="t-sm" x="641" y="98" text-anchor="middle">never stopped, never told</text>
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
  <text class="t-sm" x="478" y="234" text-anchor="middle">overflow handler</text>
  <rect class="fig-box" x="586" y="192" width="152" height="56" rx="6"/>
  <text x="662" y="216" text-anchor="middle">CPU core</text>
  <text class="t-sm" x="662" y="234" text-anchor="middle">running your thread</text>
  <line class="fig-line" x1="214" y1="220" x2="190" y2="220" marker-end="url(#f1-arrow)"/>
  <line class="fig-line" x1="398" y1="220" x2="374" y2="220" marker-end="url(#f1-arrow)"/>
  <line class="fig-line" x1="582" y1="220" x2="558" y2="220" marker-end="url(#f1-arrow)"/>
  <text class="t-sm" x="200" y="270" text-anchor="middle">poll, drain</text>
  <text class="t-sm" x="386" y="270" text-anchor="middle">one record per sample</text>
  <text class="t-sm" x="570" y="270" text-anchor="middle">counter overflow</text>
</svg>
<figcaption>In the default engine Chronon reaches into the target; in perf mode the kernel hands work to Chronon.</figcaption>
</figure>

This model also implies that, because the samples are taken from the CPU cores
themselves so to speak, **a thread that is not running cannot
produce samples.** The performance counters in the PMU only advance while the
thread is executing code on a core so if the thread is waiting for I/O (for
example under some blocking system call) and burns no cycles it means that the
kernel will write no records for it.

This makes `--perf` mode essentially a CPU-time profiler at its very core (as
opposed to Chronon's own `--mode cpu` where Chronon essentially filters out
sleeping threads out of all the samples). If your program spends a lot of its
time blocked and you use `--perf` you will essentially get an empty profile.

| | Default engine | `--perf` |
|---|---|---|
| Who schedules a sample | Chronon's timer | A CPU counter overflow |
| Time base | Wall clock | CPU time |
| Idle threads appear | Yes | No |
| Target is stopped | Only with `--blocking` or `--native` | Once, briefly, at attach |
| Stack capture | Read from target memory | Copied by the kernel into a record |
| Kernel frames | Not available | Available with permission |
| Child processes | One capture per child | Inherited into the same recording |

---

## Performance counters

All modern CPUs have a small module in the hardware called the **Performance
Monitoring Unit** (PMU). This piece of hardware exists for profilers and
debuggers to answer questions about what's going on on the CPU like "how many
instructions have been retired" or "how many branches have been mispredicted" or
"how many cache lines were missed"... The PMU keeps a bunch of registers that
count these events directly in hardware which makes it really efficient and low
overhead.

Linux exposes the PMU information through `perf_event_open(2)`. The call is all
there is, which makes it a very complicated system call. `perf`, `bpftrace`,
Java's async-profiler, and Chronon's perf mode all use this system call to do
their job.

### Counting versus sampling

A counter on its own only counts. You need some extra technology to make a profiler
out of it. To use counters to profile we need to periodically stop and record what
the program we are analyzing is doing and the state it is in. To decide when to stop
we give a set of counters a threshold and every time the counter crosses the threshold
it activates (or *overflows* in the kernel lingo) and this raises an interrupt. The kernel's
interrupt handler runs on the core that was executing the thread that caused the counter
to overflow while the thread is still running and writes down a record describing what
was going on at that time.

There are two ways to set the threshold:

- **By period.** "Interrupt every 1,000,000 cycles." This is the simpler way
  and is easy to understand but the meaning of the resulting sample rate depends
  on the clock speed, which may not be what you want. For instance, a core running
  at 800 MHz and one running at 4.8 GHz produce samples at rates six times apart.
- **By frequency.** "Interrupt about 100 times per second." In this mode the kernel
  automatically figures out the period by watching how fast the counter is actually
  advancing and adjusts the period as it goes to hold the rate near the target.

Chronon uses the latter because `--rate` is essentially expressed in samples per second
and this must mean the same thing on every machine. The rate only applies to each event
and since every event is assigned to every single thread that means that `--rate 100` roughly
means 100 samples per second *for every thread that is running on a CPU core*. If your
application has two busy threads, these will produce approximately 200 samples per second
together but if a thread is on a core half of the time then it will produce only 50.

!!! info "The kernel has an opinion about your rate"
    `/proc/sys/kernel/perf_event_max_sample_rate` caps the frequency any
    unprivileged event may request, and the kernel lowers this value on its own
    if it decides that sampling is eating too much CPU. Chronon reads the cap
    before opening anything, clamps `--rate` to it, and prints a warning telling
    you what it actually used. `--rate 0` and `--rate max` mean "whatever the
    cap currently is".

There are many counters to choose from but Chronon mostly uses the `cpu-cycles` event
as cycles are the closest proxy for what we want (the thread is burning CPU time
on a given core) and this event is available on every CPU that has a PMU and
they are extremely cheap. This doesn't mean the request cannot fail as there
are many reasons this event is not available (VMs that don't expose the PMU,
permissions, containers, seccomp...). If this event is not available Chronon
falls back to the software version of the event (`cpu-clock`) which provides a
high resolution timer that the kernel schedules for every process that only
advances while the task is running on a core. It measures essentially the same
thing but with worse resolution and costs a bit more.

---

## Opening the events

The `perf_event_open(2)` syscall takes a big struct as an argument that describes
what you want to count and how, a target to profile and a bunch of flags and gives
you back a file descriptor. This file descriptor then acts as a handle that you
can configure and control with `ioctl` and that you can then use to read counts from.
If you want to sample you need to map its buffer with `mmap(2)`.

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

To do sampling we need one buffer per CPU since different threads can be
executed on different cores and we need to treat them and sample them
individually. If we do the naive thing we would be naming all pairs of
thread-cpu by hand. This means that on a 16-core machine profiling a process
with three threads, that is 48 file descriptors before anything has been
sampled.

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

Having 48 events does not mean that we need 48 buffers. A buffer consumes memory
and having that many buffers would be crazy for a profiler so Chronon follows
the same architecture as many other profilers which implies that the first
sampling event that it opens on a given CPU allocates that CPU's ring buffer and
all the subsequent events Chronon sees on the same CPU are redirected into it
with the `PERF_EVENT_IOC_SET_OUTPUT` ioctl. With this, sixteen cores means
sixteen rings, whether the target has three threads or three hundred.

There is also another problem: how do we 'register' future threads? The way the
kernel solves this problem is by allowing us to set a special `inherit` flag. When
an event has this flag any task (thread) cloned from a task the event is attached to
automatically gets its own copy of the event, wired to the same buffer.

Chronon sets `inherit` in one of two ways:

- Without `--subprocesses`, inheritance covers **new threads** of the profiled
  process.
- With `--subprocesses`, it covers **new child processes** as well, which is
  how a whole process tree lands in one recording instead of one output file
  per child.

Of course things are not that easy and some kernels refuse to allow inheritance only
for threads. When Chronon fails to configure this (when the configuration call
fails with `EINVAL`, `ENOSYS`, or `EOPNOTSUPP`) it retries without it and falls
back to noticing new threads from the lifecycle records described further down.

### First things first

Before the first sample arrives, Chronon needs to do a bunch of bureaucracy and prepare
a snapshot of what's mapped in the target's memory space so we can symbolize later. Chronon
essentially records what file is mapped where so that an instruction pointer
can later be turned into "offset 0x1a40 in `libssl.so.3`".

Depending on how you run Chronon we solve this differently:

**`chronon run --perf -- <command>`.** Chronon forks a child that blocks on a
pipe before calling `execve`. That gives Chronon a real pid for a process that
has not run any instruction yet. It opens every event with `enable_on_exec` set
so counting begins when the program finishes the `execve` and then it releases the
pipe. Nothing is missed and nothing needs to be stopped, because there was nothing
to stop.

**`chronon run --perf --pid <pid>`.** Since here the process is already running and
there is no equivalent trick Chronon can do, we need to stop the process to do our
accounting. The summary of the sequence is:

1. Send `SIGSTOP` (through the target's pidfd when one is available, otherwise
   `kill(2)`), and skip this entirely if the process is already fully stopped.
2. Poll `/proc/<pid>/task` every 5 ms until every thread is in state `T` and the
   thread list is identical across two consecutive reads. A process that never
   settles is abandoned after two seconds.
3. Open the events for every thread on every CPU. They are created disabled, so
   nothing is counted yet.
4. Read `/proc/<pid>/maps` and record the initial module set.
5. Enable every counter, then send `SIGCONT`.

The application is stopped from steps 2 to 4 since that makes the snapshot
consistent, as no `mmap`, `munmap`, `dlopen`, or `execve` can land between the
read of `/proc/<pid>/maps` and the first sample that needs it. It is not
instantaneous, and it grows with thread count and core count because step 3
opens one file descriptor per pair. It is also the only moment in a perf-mode
recording where the target is deliberately paused.

### Other counters Chronon uses

| Attribute | Value | Why |
|---|---|---|
| `type` / `config` | `cpu-cycles`, else `cpu-clock` | CPU-time semantics, hardware first |
| `freq` | `--rate`, clamped to the kernel cap | Same sample rate on every machine |
| `sample_type` | `IP`, `TID`, `TIME`, `CALLCHAIN`, `REGS_USER`, `STACK_USER` | Everything needed to unwind offline |
| `exclude_kernel` | `!--kernel` | Kernel frames are opt-out, permission permitting |
| `exclude_callchain_user` | always set | User frames come from DWARF, not from the kernel's walk |
| `clockid` | `CLOCK_MONOTONIC` | One clock so per-CPU streams can be merged |
| `sample_id_all` | set | Non-sample records also carry a tid and a timestamp |
| `inherit` | threads, or children with `--subprocesses` | Follow tasks created after attach |
| `mmap` / `comm` / `task` | set | Learn about `mmap`, `execve`, `fork`, and `exit` |
| `enable_on_exec` | spawned targets only | Start counting exactly at `execve` |
| `wakeup_watermark` | ring capacity ÷ 8 | Wake the reader on bytes, not on record count |

---

## The ring buffer

The samples that the kernel makes are produced inside an interrupt handler on
the CPU that took the interrupt because one of the counters overflowed. The
kernel is very restricted about what it can and cannot do at that time and it
cannot write to a file, allocate or block. What it can do is append bytes to a
buffer that the kernel has preallocated and shared with the profiler. This is
why the profiler needs to call `mmap(2)` on a perf event file descriptor to get
a buffer. This is the buffer that the kernel will send data to. The mapping has
a very specific shape: **one metadata page, followed by a power-of-two number of
data pages**.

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
<figcaption>The metadata page is the whole protocol: one cursor the kernel owns, one cursor the reader owns, and a data area sized so that wrapping costs a mask.</figcaption>
</figure>

### The two cursors

The metadata page holds a struct called `perf_event_mmap_page`. Two fields in it
carry the entire producer/consumer protocol:

- **`data_head`** is written by the kernel and read by Chronon. It is a
  monotonically increasing byte count. It basically means "this much data has ever
  been produced".
- **`data_tail`** is written by Chronon and read by the kernel. It is the
  matching "this much data has ever been consumed".

It's important to notice that neither of these is an index into the buffer. They are absolute
positions that never wrap, which is why you can compare them without ambiguity (remember
this is a ring buffer). The actual byte offset is recovered by masking, and
masking is correct only because the data area is a power of two in size:

```
offset = position & (data_size - 1)
```

The difference `head - tail` is how many unread bytes are sitting in the ring.
If that difference ever reaches the buffer size, the ring is full and the kernel
starts discarding.

### Memory barriers

Of course dragons start to appear since now we are dealing with ring buffers.
The kernel writes record bytes and then advances `data_head`. Chronon reads
`data_head` and then reads the record bytes. But these are two different
uncoordinated actors in this game. This means that if we are on a CPU with weak
memory ordering, these two things can be observed out of order: a reader could see a
new head before it sees the actual data behind it and therefore will parse
garbage. To avoid this we need to use memory barriers to make all this dance safe:

1. After reading `data_head`, Chronon issues an **acquire** fence before
   touching any record bytes. This pairs with the kernel's release of those
   bytes, so everything the head promises is really there.
2. Before writing `data_tail`, Chronon issues a full fence. Publishing the tail
   is what gives the kernel permission to overwrite that space, so every read of
   those bytes has to be complete before the permission is granted.

Chronon hands out records as borrowed slices into the live mapping wherever it
can, which means a record's bytes must stay valid for as long as anything holds
it. The tail is therefore not advanced when a record is *parsed*, but when it is
*dropped*. Because records can be released out of order, completed ranges are
coalesced and the tail is only pushed forward across a contiguous prefix. A
record still in flight holds the tail behind it, exactly as it should.

### Wrapping the ring

The kernel appends records back to back with no padding so at some point one of
these records will land across the end of the data area. In this situation we
will have some of the bytes of the event at the start of the buffer and the rest
will be at the end. There is no sane way to hand out a contiguous slice for this
record so we need to essentially copy the data into an aligned scratch space and
parse the copy. This is the only case where data is actually copied and not just
borrowed.

Readers may know that there is a cute trick using mmap to avoid this but unfortunately
the kernel makes the trick impossible to do because it keeps the internal buffer
mapping private.

### Sizing the ring

The capacity of the ring is a tunable the profiler can set and has some fun consequences
since memory associated with it is pinned. Chronon sizes each ring to hold **32
samples' worth of stack snapshot**:

```
capacity = max(stack_size, page_size) × 32,   rounded up to a power of two,
                                              floored at 64 KiB
```

This is because the samples contain part of the application stack (for DWARF unwinding) and
we ask for as much of the stack as the kernel can provide, which currently is 64 KiB
on a 4 KiB-page host. This is why unprivileged perf mode so often fails for
reasons that have nothing to do with `perf_event_paranoid`. The per-user budget
starts from `/proc/sys/kernel/perf_event_mlock_kb`, which defaults to 516, and
the kernel scales it linearly with the number of online CPUs. That works out to
roughly 516 KiB per CPU against a request of 2 MiB per CPU, about four times
over.

To avoid failing because we are too ambitious, when `mmap` fails because of this
Chronon halves the page count and tries again, repeating down to the smallest ring
that can still hold one complete record. Recording continues with a smaller buffer and a higher
chance of dropping events, which the statistics will tell you about afterwards.
Rings are also capped at 256 MiB per CPU and share a 1 GiB budget across the
whole recording.

Lowering `--native-stack-size` shrinks the ring proportionally and is usually
the fastest way out of a memory-lock failure.

### Waking up

Chronon does not spin on `data_head`. Each ring's file descriptor is registered
with an event loop and the event is configured with a **wakeup watermark** of
one eighth of the ring's capacity. The descriptor becomes readable once that
many unread bytes have accumulated, so a 2 MiB ring wakes its reader every
256 KiB rather than on every sample. Chronon polls those descriptors with a
100 ms timeout, which also gives the loop a regular tick for checking whether
the target is still alive and whether the requested duration has elapsed.

### When the ring fills up

If Chronon does not drain fast enough, the kernel does the only thing it can:
it drops new samples and counts them. The count comes back in two forms, a
`PERF_RECORD_LOST` record in the stream and a lost counter readable from the
event, and Chronon reads both.

Dropped events do not corrupt a profile. They thin it out, unevenly, because the
busiest CPUs are the ones that fill their rings first. Chronon warns when loss
exceeds one percent of all events and tells you what to do about it: lower
`--rate`, profile fewer processes, or leave the machine some spare capacity.

Loss has one effect beyond thinning. The same ring carries the lifecycle records
that describe new mappings, new threads, and `execve` calls, so a batch of
dropped events can also mean a missed `mmap`. Chronon counts those batches
separately as *lifecycle gaps* and schedules a reconciliation sweep against
`/proc` to repair what it can.

---

## What one sample record contains

A `PERF_RECORD_SAMPLE` is a flat, self-describing blob. Its exact contents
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
  <text class="t-sm" x="386" y="107">Where the thread was when the counter overflowed.</text>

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
<figcaption>The kernel does not walk user stacks. It photographs them, and the walking happens later, in Chronon's process, where DWARF tables can be consulted.</figcaption>
</figure>

The last two fields deserve an explanation, because they are the reason perf
mode produces usable native stacks at all.

### Why the kernel copies raw stack bytes

When the kernel triggers the interrupt handler, it essentially runs in a context
where almost nothing is allowed. It cannot take page faults, cannot sleep,
cannot allocate, and certainly cannot parse the `.eh_frame` section of a shared
library to work out where a return address lives. So it cannot unwind a modern
user-space stack, which on x86-64 usually has no frame pointers at all.

What it *can* do is copy bytes. `PERF_SAMPLE_STACK_USER` asks the kernel to
memcpy a window of the user stack, starting at the stack pointer and running
toward higher addresses, straight into the record. Combined with
`PERF_SAMPLE_REGS_USER`, which captures the registers at the moment of the
interrupt, that gives a complete frozen snapshot of the thread. The hard work of
turning it into frames is deferred to a context where the hard work is allowed.

This is the same stop-read-resume idea that
[Native Stack Unwinding](native-unwinding.md#why-we-must-stop-the-target)
describes for `--native`, with the roles rearranged. There, Chronon stops the
thread with `ptrace` and does the copying itself. Here the thread is already
stopped, by an interrupt, and the kernel does the copying. Neither can unwind
while the thread is running, and both defer the unwind.

A perf record's `size` field is 16 bits, so no record can exceed 65,535 bytes,
and the stack copy has to fit inside one alongside everything else. The kernel
also requires the requested size to be a multiple of 8. The largest request that
respects both is **65,528 bytes**, and that is what Chronon uses by default in
perf mode; it rounds a smaller `--native-stack-size` up to the next multiple of
8 and rejects a larger one with a message naming the ceiling. When the rest of
the record leaves less room than that, the kernel copies less and says how much
it managed in `dyn_size`.

64 KiB covers a deep stack comfortably; a typical frame is tens to hundreds of
bytes. But the ceiling is fixed by the record format, which is why perf mode
truncates very deep recursion more often than `--native` does. When
the unwinder runs off the end of the copied window, the stack ends there and a
`<stack truncated>` marker is appended so the truncation is visible in the
output rather than silently mistaken for a shallow stack.

---

## Draining the rings in time order

Chronon now has *N* rings, one per CPU, each filling independently. Records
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
<figcaption>Ordering comes from a hold-back rule. Nothing leaves the merge until no unread ring could still contribute something earlier.</figcaption>
</figure>

Chronon reads the rings round-robin in a fixed order, pushing every record it
finds into a min-heap keyed by timestamp. The heap alone is not enough: popping
the smallest timestamp is only safe if no ring could still yield something
smaller. So a record is held until **every** ring has been visited in a round
after it was inserted. Once that condition holds, the record at the top of the
heap is provably the earliest record that will ever exist, and it can be
released.

Records inserted with identical timestamps keep their insertion order, so the
merge is stable. If a ring fails to decode partway through a round, the round is
aborted rather than completed, which keeps the partial results from becoming
eligible for release before the round is retried.

---

## Unwinding in Chronon's process

Each released sample arrives as a register set and a blob of stack bytes. Turning
that into a call chain is where perf mode rejoins the pipeline documented in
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

An address outside that window fails the read, framehop reports it, and the walk
stops with a truncation marker. Unwind steps that had to fall back from DWARF to
frame pointers are counted by reason, and so are the failures, which is what the
fallback and error tables in `--show-stats` are showing you.

### Kernel frames and user frames

Kernel frames and user frames come from different places in the same record, on
purpose.

For **kernel** frames, the kernel's own callchain is authoritative and cheap.
Kernel code is compiled with frame pointers, the kernel knows its own text
layout, and the walk happens in the interrupt handler at essentially no cost.
Chronon takes the kernel prefix of `PERF_SAMPLE_CALLCHAIN` as-is.

For **user** frames, the kernel's callchain is close to useless, because in the
handler it can only follow frame pointers, which most release builds omit.
Chronon sets `exclude_callchain_user` so the kernel does not bother producing
that half, and unwinds from the registers and the stack copy instead. Any user
callchain frames that arrive anyway are dropped and counted as
`ignored_user_callchain_frames`.

The two halves are then concatenated, kernel frames first (they are the
innermost, closest to the interrupt), then the DWARF-unwound user frames beneath
them.

---

## Where the Python frames come from

Everything so far produces machine addresses. In the default engine, Python
function names come from reading CPython's frame objects out of the target's
memory. Perf mode never reads the target's memory, so that route is closed.

The route it uses instead has existed in CPython since 3.12, and it works
because of a trick borrowed from JIT compilers.

### The trampoline

When perf support is enabled, CPython stops calling its evaluation loop
directly. For each code object it executes, it allocates a tiny stub of machine
code, a **trampoline**, into an anonymous executable mapping, and calls the
evaluation loop through that stub. The stub does nothing interesting; its entire
purpose is to occupy a distinct range of addresses so that a stack containing it
can be attributed to one specific Python function.

Then CPython writes a line to a file at `/tmp/perf-<pid>.map` describing the
range:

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
<figcaption>The perf map is the only channel between the interpreter and the profiler in perf mode, and it is a plain text file the interpreter appends to as it runs.</figcaption>
</figure>

### Reading it back

When Chronon symbolizes a frame whose address falls in an anonymous mapping
(`//anon`, `[anon:…]`, `[heap]`, and the handful of other names the kernel uses
for memory with no backing file), it consults that process's perf map. Entries
are sorted once by start address and looked up by binary search. A name starting
with `py::` becomes a Python frame carrying a function name and a file; anything
else becomes an ordinary native frame from a JIT.

The interpreter appends to the file as new code objects are executed, so Chronon
re-reads it when its size or timestamp changes, and applies the new entries to
later samples.

### Turning it on

Python perf support is off by default because trampolines cost a little on every
call. It is enabled with `-X perf` or `PYTHONPERFSUPPORT=1`, and the two entry
points differ:

- **Spawning** (`chronon run --perf -- python app.py`) sets
  `PYTHONPERFSUPPORT=1` in the child's environment. Nothing else is needed.
- **Attaching** (`chronon run --perf --pid 1234`) cannot change the environment
  of a process that is already running. If the target was not started with perf
  support, the perf map does not exist, and no Python frames can be recovered.

Chronon checks for `/tmp/perf-<pid>.map` at attach time when the target looks
like Python, and warns if it is missing. Recording still proceeds: the native
and kernel frames are perfectly good, you just get `_PyEval_EvalFrameDefault`
where you wanted `process_data`.

!!! warning "Trampolines are installed lazily"
    A code object gets a trampoline the first time it is executed with perf
    support enabled. Functions that ran before support was turned on keep
    calling the evaluation loop the old way and never appear by name. This is
    why enabling perf support in the middle of a run is not equivalent to
    starting with it.

Chronon also drops samples whose entire stack is three frames or fewer and
contains the interpreter's trampoline entry symbol. Those are samples caught
inside the trampoline itself, before it has established a frame, and they
attribute time to a stub that is not where the program is. They are counted as
`filtered_stack_samples` rather than silently discarded.

### Cleaning up

Perf maps are files in `/tmp` that the interpreter never removes. When Chronon
spawned the target, it takes responsibility for them: it records each map's
device, inode, size, and timestamps while the process is alive, and after the
process is gone deletes only the files still matching that exact identity. A map
replaced by a different process that reused the pid is left alone.

---

## Tracking a changing process

Sample records are not the only thing in the ring. Chronon also asks for the
lifecycle records, and they are what let a recording stay correct while the
target loads libraries, spawns threads, and replaces itself with `execve`.

| Record | What it means | What Chronon does |
|---|---|---|
| `PERF_RECORD_MMAP2` | A file was mapped into a process | Add it to that process's module table so later addresses resolve |
| `PERF_RECORD_COMM` | A task was renamed, usually by `execve` | Treat a confirmed exec as an epoch boundary and retire every module |
| `PERF_RECORD_FORK` | A thread or process was created | Track the new thread, or clone the parent's module table for a new child |
| `PERF_RECORD_EXIT` | A task exited | Retire the thread; retire the process only once `/proc` or a pidfd confirms the group is gone |
| `PERF_RECORD_LOST` | The kernel dropped events | Count the loss and schedule a reconciliation sweep |

Two of these are subtler than they look.

**Exec is a hard reset.** After `execve` the process keeps its pid but has an
entirely new address space. Every module recorded before that point is
meaningless, so Chronon retires all of them and lets the `MMAP2` records that
follow rebuild the table. It deliberately does not read `/proc/<pid>/maps` at
that moment, because doing so would race ahead of records still in the ring and
put mappings in the stream before the exec that created them. Chronon also
double-checks: a `COMM` record not flagged as an exec is only treated as one if
the executable's device and inode actually changed.

**An exiting thread group leader is not an exiting process.** A leader that
calls `pthread_exit` produces an `EXIT` record with `pid == tid` while its
siblings keep running. Chronon retires the thread and waits for a pidfd or
`/proc` to confirm group death before tearing down the process.

Records can also be lost, which means a mapping can be missed. There is a
backstop for that: if a sample's instruction pointer falls outside every known
mapping for its process, Chronon re-reads `/proc/<pid>/maps` once for that page
and registers what it finds. The "once per page" throttle keeps a genuinely
unmappable address (a JIT region, a deleted file) from turning every sample into
a procfs read.

---

## The spool file

Symbolization is expensive. Resolving one address can mean opening an ELF file,
parsing DWARF, and reading a debug file from disk or from a debuginfod server.
Doing that on the thread that drains the rings would be a mistake: while it is
parsing, nobody is draining, and while nobody is draining, the kernel is
dropping samples.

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
<figcaption>The file is a pressure valve. The recorder can run ahead when symbolization is slow, and the reader can catch up later without any of the samples in between being lost.</figcaption>
</figure>

The **recorder thread** drains the rings, merges them into time order, unwinds
each sample, and appends the result to a spool file in a compact binary format.
Frames, stacks, threads, and modules are interned as they are written, so a stack
that has been seen before costs a couple of integers rather than a list of
addresses. Nothing on this path touches a symbol file.

The **output thread** memory-maps that file and tails it, decoding records as
they appear. A record that is cut off at the current end of the file is simply
retried after the writer appends the rest. This thread does the symbolization,
converts each stack into Chronon's own frame representation, and hands it to the
collectors that write your `.svg`, `.chronon`, or Pyroscope stream. It keeps its
own caches, one mapping resolved stacks to already-prepared collector stack ids
and one mapping frames to converted frames, both bounded and cleared when they
hit their limits.

The spool is a temporary file marked disposable, which lets the reader release
space as it goes: after a batch is consumed, the
range behind it is removed with `fallocate(FALLOC_FL_PUNCH_HOLE)`. The file keeps
its logical length but stops occupying blocks, so an hour-long recording does not
leave a multi-gigabyte file behind. The trade is that a disposable spool cannot
be replayed from the beginning, which is fine here because Chronon is consuming
it live.

### Interrupting a recording

The split makes Ctrl-C mean two things, and both are useful:

- The **first** interrupt stops capture. The recorder stops draining and closes
  its events, but the output thread keeps going until it has consumed everything
  already in the spool, so you get a complete profile of the time you recorded.
- A **second** interrupt cancels the drain as well. Nothing is written, and any
  pre-existing file at the output path is left untouched.

Chronon also refuses to publish a profile it does not believe in. If the capture
fails, or if the run produced zero samples that reached the output, no file is
written and any stale file from a previous run is removed rather than left to
look like a fresh result.

---

## Kernel frames

`--kernel` is on by default. When it is set, `exclude_kernel` is cleared and the
kernel prefix of each callchain arrives with the sample.

Resolving those addresses is a different problem from user-space symbolization.
There is no per-process ELF mapping to hand a symbolizer; there is one running
kernel, its address layout is randomized at boot by KASLR, and the symbol table
is behind a permission check. Chronon reads `/proc/kallsyms`, which is the live
kernel's own table and already reflects the current KASLR slide, and keeps the
symbols nearest the sampled addresses. When kallsyms is unreadable or has been
zeroed by `kptr_restrict`, it falls back to a `System.map` file and rebases it
against known kernel text addresses to recover the slide. A kernel frame that
still cannot be named appears as `[kernel]` with its raw address, so kernel time
is visible in the profile even when it cannot be attributed.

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

The `CAP_PERFMON` capability grants the same access without changing the sysctl
globally, and is the better choice on a shared machine.

!!! tip "Permission errors are not always about paranoia"
    A denial at the `mmap` step rather than the open step is a memory-lock
    problem, not a paranoia problem. Chronon says so in the error, because the
    fix is different: raise `kernel.perf_event_mlock_kb` or lower
    `--native-stack-size` instead of lowering `perf_event_paranoid`.

---

## Reading the statistics

`--show-stats` prints what the recording actually did, which is the fastest way
to tell a thin profile from a broken one.

| Counter | Meaning | What a large value suggests |
|---|---|---|
| `Perf events` | Sample records the recorder saw | The raw supply from the kernel |
| `Decoded samples` | Records that became a stack in the spool | The gap from the line above is per-sample failure |
| `Output samples` | Samples that reached a collector | The gap from the line above is filtering |
| `Kernel lost events` | Samples the kernel dropped | Draining is too slow; lower `--rate` |
| `Missing PID/TID samples` | Records with no owner | Rare; usually a very short-lived task |
| `Idle TID samples` | Samples attributed to the idle task | Normal in small numbers with kernel frames on |
| `Empty stack samples` | Stacks that unwound to nothing | Registers or stack bytes were unusable |
| `Truncated stack markers` | Stacks that ran off the copied window | Deep stacks; the 64 KiB ceiling was reached |
| `Ignored user callchain frames` | Kernel-walked user frames, discarded | Expected; Chronon unwinds these itself |
| `Chronon filtered bad stacks` | Trampoline-only stacks removed | Expected in small numbers with Python perf support |
| `Successful frame-pointer fallback steps` | Unwind steps DWARF could not do | Modules without usable `.eh_frame` |

Sample errors are broken out by kind underneath, with a bar chart. The kinds map
to specific failures: registers missing from the record, the stack copy being
empty, the copy being too small to finish the walk, and the individual framehop
errors (the walk not advancing, a null return address, a frame pointer moving
backwards, an arithmetic overflow). A profile with a high truncation count and a
high "stack copy too small" count is telling you the same thing twice.

---

## Differences from the default engine

Several things the default engine does have no equivalent through this
interface, and some of them are the reason you would keep using the default
engine.

| Capability | Default engine | `--perf` |
|---|---|---|
| Wall-clock, CPU, GIL, and exception modes | Yes | CPU time only |
| Idle and blocked threads | Visible | Invisible |
| Per-thread GIL, GC, and CPU status flags | Yes | Every sample is on-CPU by construction |
| Local variable inspection (`--locals`) | Yes | No; there is no read of target memory to inspect |
| `--blocking` consistency control | Yes | Not applicable; samples are already atomic |
| Python frames without cooperation | Yes | Requires `-X perf` in the target |
| Kernel frames | No | Yes, with permission |
| Whole process trees in one file | One file per child | One recording |
| Works on macOS | Yes | Linux only |

There is one property perf mode gets for free that is hard to get any other way.
A sample is taken inside an interrupt on the thread being sampled, so it is
atomic by construction: there is no window during which the thread can push or
pop a frame between two reads. The torn stacks that
[Blocking vs Non-blocking](blocking-mode.md) exists to discuss cannot happen
here, and there is no `--blocking` flag because there is nothing for it to fix.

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
<figcaption>The split is about when the unwind happens. Deferring it keeps recording cheap and the raw data reusable; doing it during capture keeps the stack bytes off the disk entirely.</figcaption>
</figure>

Deferring the unwind keeps recording cheap and leaves a capture you can
re-analyze later. It is paid for in bytes. Profiling a CPython 3.14 process with
roughly 50-frame stacks, 10 seconds at 4,999 Hz, both tools collecting about
50,000 samples with 64 KiB stack windows on a 32-core x86-64 box:

| | `perf record` | `chronon run --perf` |
|---|---|---|
| Time to a finished profile | 11.7 s recording, then 1.9 s in `perf script` | 10.2 s, with nothing left to post-process |
| Bytes written | 3.3 GB of `perf.data` | 620 KB of output, and a spool reclaimed as it is read |
| Peak memory | 3.3 GB | 231 MB |

The per-sample unwinding cost is close to a wash: `perf script` resolved those
50,000 samples at roughly 26,000 a second, and Chronon sustains roughly 23,000 a
second while also capturing. What differs is that Chronon spends it during the
recording rather than after, and never puts a stack copy on disk.

!!! tip "Match the ring size when you compare"
    `perf record` defaults to a 512 KiB ring per CPU, against Chronon's 2 MiB.
    At 4,999 Hz with DWARF stacks that default lost enough records that the
    `MMAP2` for the main executable never arrived, and every frame in the
    interpreter came back as `[unknown]`. `perf record -m 512` fixes it. This is
    the failure the [lifecycle gap](#when-the-ring-fills-up) counters exist to
    make visible.

### When to reach for `perf` instead

Perf mode answers one question: where is this Python process spending CPU time,
down through the C extensions and into the kernel. `perf` is a general
instrument. Use it to profile the whole machine rather than one process tree,
for events other than cycles (cache misses, page faults, scheduler tracepoints,
branch records), for `perf annotate` and instruction-level attribution, or when
you want a `perf.data` to keep, re-analyze, or hand to someone else.

Reach for perf mode when the target is Python and you want Python frames
stitched into the native ones instead of a flat symbol list, when you want
output a profiling UI opens directly, when the profile should stream somewhere
while the process is still running, or when the recording is long enough that
`perf.data` becomes the problem you spend the afternoon on.

---

## Summary

```mermaid
flowchart TD
    A["Open perf events<br/>(one per thread × CPU)"] --> B["Kernel counts CPU cycles"]
    B --> C{"Counter overflows"}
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
| Native user | DWARF unwind of the copied stack, symbolized from ELF and debug files | Nothing; `.eh_frame` is almost always present |
| JIT | The same perf map, for entries without a `py::` prefix | The JIT writes a perf map |
| Kernel | The kernel's own callchain, symbolized from kallsyms | `--kernel` and enough permission |
| `<stack truncated>` | The unwinder ran off the copied window | Raise `--native-stack-size`, up to the 64 KiB ceiling |

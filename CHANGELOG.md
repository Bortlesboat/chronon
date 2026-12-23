# Changelog

All notable changes to Chronon are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This file is the single source of truth for the [docs site changelog
page](https://hudson-trading.github.io/chronon/changelog/).

## [Unreleased]

### Added

- Add OpenTelemetry span labels to Pyroscope samples for Linux targets that use ARM64 glibc, ARM64 musl, or x86-64 musl.
- `chronon dump --json` writes the dump as one JSON object per process. The
  output includes the structured values that `--locals` reads.

### Fixed

- Keep tracking a subprocess that still shares its parent's memory when `kcmp`
  is unavailable (for example under Docker's default seccomp profile), instead
  of attaching to the parent's interpreter in its place.
- Correct the Gecko examples and notes that combined `--format gecko` with an
  explicit non-wall `--mode`.
- Preserve the source filename and frame locals in dumps of Python files named `~`.
- Read sets and frozensets on free-threaded CPython 3.13 when the runtime omits
  the set offsets.
- `chronon run --subprocesses` profiles child processes on Linux when
  `ptrace_scope` is 1, the default on Ubuntu. Every child failed with
  `attach failed: permission denied`. `--blocking`, `--native`, `--native-only`,
  and `--syscalls` still need more privileges there.
- On Linux, `--subprocesses` could profile the parent in place of a Python child
  that had not called `exec` yet. Chronon now waits for the `exec`.

## 0.17.1 - 2026-11-26

### Added

- Install the native CLI, Python API, and Jupyter support from one
  `chronon-profiler` Python wheel. Source builds also include the CLI.
- Publish the CLI and its library dependencies to crates.io through the release workflow.

### Changed

- Syslog usage telemetry is off by default. Set `CHRONON_TELEMETRY=1` to enable it.
- Use the published `wholesym-stackpulse` packages for native symbol resolution.
- `NativeOnlyUnwinder::sample_all_threads` returns `Error::ExecTransition` after
  exec. Call `handle_exec_transition` before the next capture attempt.

### Fixed

- On Linux, native-only profiles reset memory handles and native metadata after
  `exec`. This prevents empty stacks and stale function names.
- Linux native-only module discovery retries while the dynamic loader initializes
  `DT_DEBUG`. Chronon also reports incomplete native thread scans.
- Chronon reports GSYM cache errors only when you enable GSYM generation.
- macOS source builds omit unused Linux dependencies.

## 0.17.0 - 2026-11-17

### Added

- Link Pyroscope samples to OpenTelemetry spans with `chronon run --otel-context`.
  On Linux x86-64 with glibc, Chronon reads published thread context and adds
  `trace_id` and `span_id` labels to Pyroscope samples. The application must
  publish the shared context. See the
  [setup guide](https://hudson-trading.github.io/chronon/guide/how-to/#how-to-link-pyroscope-profiles-to-opentelemetry-spans)
  for Grafana and Tempo configuration. The option does not support `--perf`
  or `--native-only`.

- Set exact permissions for a control FIFO or Unix socket with
  `chronon run --control-mode`. The octal mode overrides the process umask,
  so you can grant another user or group access to runtime controls.

### Changed

- `chronon dump --locals` now limits capture work across the whole dump.
  Large nested values retain omission markers when capture or display limits
  prevent a complete preview.

### Performance

- Flamegraph and collapsed-stack profiles use less memory when call stacks
  share frames. Collapsed-stack output also uses less memory when Chronon
  writes the final profile.

- On macOS, Chronon finds Python runtimes faster and uses less CPU during
  native and hybrid capture, particularly when threads are idle.

- On Linux, native profiles of applications with large libraries, such as
  Rust builds, use less profiler CPU and temporary memory.

- High-rate capture uses less CPU to check whether the target process exited.

### Fixed

- Profile durations now reflect the achieved sample rate when Chronon cannot
  reach the requested rate. Binary replay and merged profiles retain each
  process's sample interval. Low-rate warnings show the achieved rate and
  suggest a lower rate.

- Perfetto profiles now retain the original sample timestamps and gaps from
  pauses or sample filters. Replay with a lower sample rate also retains
  these timestamps.

- Nonblocking Python profiles count short function calls more accurately
  when functions return during capture.

- On Linux, target processes and their parents no longer remain stuck at exit
  when a traced worker exits between Chronon's status checks.

- Python capture fixes a thread-exit race that can corrupt memory in the
  target process.

- Stack dumps retain source context for repeated frames in large files.
  Valid source lines before invalid UTF-8 also remain visible.

## 0.16.0 - 2026-10-14

### Added

- Save profiles for `go tool pprof` and other pprof-compatible tools with
  `chronon run --format pprof` or `chronon replay --format pprof`.
  This also works with Linux perf capture and merged subprocess profiles.

- On Linux, profiles now show operating-system thread names in Firefox
  Profiler, Speedscope, and Perfetto. Binary captures retain these names
  through replay and merge, so worker threads are easier to identify.

### Changed

- `chronon run --subprocesses` now finds Python workers behind shell scripts
  and other non-Python launchers. Chronon continues to profile workers after
  their parents exit. A worker can still escape discovery if it starts a
  new session and its parent exits before Chronon finds it.

- With `--subprocesses --control`, pause and resume commands now apply to
  all attached workers. New workers respect the pause state. Snapshot
  replies identify unreachable workers with or without `--merge`.

- Binary replay now accepts `--binary-compression false` for uncompressed
  output. This also works with merged profiles. Compression remains on by default.

### Performance

- Binary profiles use less disk space and replay faster, particularly for
  workloads with repeated call stacks.

- On Linux, `--blocking` capture causes fewer interruptions to Python
  threads that remain asleep.

### Fixed

- Profiles of Python applications in Linux containers now identify threads
  correctly and use the application's own Python executable and libraries.

- Stack dumps with source context now show source files from the target
  container, instead of unrelated files at the same path on the host.

- Python profiles no longer lose caller frames when a function returns
  during a sample. Brief stack changes also cause fewer failed samples.

- Linux perf capture loses fewer samples when it attaches to a large
  process tree.

- Native profiles find newly loaded libraries sooner, which prevents
  incomplete stacks while an application loads extensions.

- On macOS, native profiles resolve more system-library functions.
  Libraries that disappear during attachment no longer abort startup.

- Dumps of nested local variables now show an omission marker when long
  values leave insufficient space for the rest of a container.

## 0.15.0 - 2026-09-25

### Added

- Use `--subinterpreters` to include Python subinterpreters in a recording.
  The option is also available in the Python API and Jupyter `%%profile`.
  Recordings still capture only the main interpreter by default.
- On 64-bit Linux, native profiles and stack dumps can show JIT-compiled
  functions from supported runtimes, including Numba code compiled with
  `NUMBA_DEBUGINFO=1`. Perf recordings and core-file dumps can also recover
  these frames when the required debug information is available.
- An experimental interface lets LLM agents investigate Chronon binary
  profiles. The `chronon-query` command returns bounded JSON answers and
  suggested follow-up queries about hot frames, call paths, and changes over
  time. The command is available when building from source.

### Changed

- Native-only profiles report per-thread CPU state in `cpu` and `all` modes.
  Wall-mode samples no longer set the `on_cpu` flag.

### Fixed

- Large Python functions now retain source line numbers in profiles.
- Free-threaded Python profiles now retain correct source lines when another
  thread starts running previously sampled code.
- Replacing Python code no longer leaves old or missing source lines in a
  profile.
- Native samples retain the correct function names when a library is replaced
  or removed before the samples are processed.
- Brief library replacements no longer cause native samples to be attributed
  to an earlier version of the library.
- Native profiles retain function names when a library file becomes
  unreadable or disappears before its samples are processed.
- On macOS, native profiles remain accurate while libraries load and unload.
- Binary profiles remain readable after an output failure, including a partial
  write or failed snapshot. Successfully saved samples remain available.
- Profiling continues when threads exit during collection.
- On Linux, stopping `chronon run` now cleans up child processes even if the
  launched command has already exited, while preserving its exit status.
- Chronon more reliably resumes target threads that were paused when a
  recording stops.
- Native-only recordings made through the Rust API now respect the configured
  thread filter.

### Performance

- Profiler overhead is lower during repeated Python and native stack sampling
  and library checks.

## 0.14.3 - 2026-09-15

### Changed

- Perf statistics now distinguish native unwind issues from decoded samples and
  label successful frame-pointer fallback steps more clearly.

### Performance

- Dumping Python locals now batches reads of container entries, reuses type and
  descriptor metadata across frames, and reduces hashing and allocation work.

### Fixed

- On Linux, Chronon now releases outstanding tracing stops during sampling,
  pauses, error handling, and shutdown, and keeps track of exiting threads until
  their exits are collected.
- On Linux, genuine `SIGTRAP` signals and pending signals recovered during
  detach are now delivered to the target process.
- Live stack dumps now retry incomplete collections for up to 500 ms, preserve
  available Python frames while native stops are pending, and explain missing
  native frames on the affected thread. Usable partial results are retained if
  a later attempt fails.
- On Linux, shutdown now continues tracing cleanup until all tracked threads
  are detached or their exits are collected. Shutdown can wait indefinitely if
  a target remains in uninterruptible kernel sleep; stack dump output is flushed
  before this cleanup begins.

## 0.14.2 - 2026-09-07

### Added

- On Linux, `chronon run --perf` can now send a live profile to Grafana
  Pyroscope and save one local profile in the same run. Select one local output
  format and add `--format pyroscope`.
- `--show-stats` now reports when Chronon recovers native stack frames from
  frame-pointer data. These recoveries are separate from failed samples.

### Changed

- `chronon run --perf` now creates each output while it records. A long
  recording no longer needs a second processing step after capture. Chronon
  also releases temporary disk space after it processes the data.

### Fixed

- On macOS, a process started through `chronon run` no longer exits unexpectedly
  when Chronon finishes its startup checks and detaches from the process.
- Chrome Trace output now uses the correct names for blocked system calls.
- Native profiles on x86-64 now find more caller functions when stack recovery
  depends on processor registers that Chronon did not previously save.
- On Linux, a thread that exits during collection no longer causes a false
  permission error.

## 0.14.1 - 2026-08-28

### Changed

- Native and hybrid profiles now omit low-level operating-system and C-runtime
  startup functions from the bottom of stacks, making application code easier
  to read.

### Performance

- Profiling Python workloads with repeated call stacks now uses less profiler
  CPU and reads the target process's memory less often. A steady-stack benchmark
  captured 24% more samples with 17% fewer instructions and 25% fewer memory
  reads; a benchmark with changing stacks improved by about 23%, with no
  increase in memory use.
- Native and hybrid profiling now continues collecting samples while Chronon
  loads large symbol and debug files or writes profile output, reducing gaps in
  recordings.

### Fixed

- On Linux, Chronon no longer stores generated GSYM files in a shared build
  directory. It stores them in the current user's cache
  (`$XDG_CACHE_HOME/chronon/gsym`, or `~/.cache/chronon/gsym` by default).
  Chronon still finds existing GSYM files in configured debug directories.
- Hybrid profiles no longer lose otherwise valid samples during the brief
  moments when CPython enters or returns from a Python function. Python and
  native frames are also combined correctly when the CPython binary has
  stripped or renamed native symbols.
- Firefox Profiler (Gecko) output now represents time between collected samples
  as a gap instead of inserting synthetic empty samples.

## 0.13.1 - 2026-08-21

### Added

- **Chronon now uses GSYM files for full native symbolization on Linux.** It
  checks installed sidecars and a Build ID cache before DWARF. Existing GSYM
  files need no flag. Pass `--with-gsym` or set `CHRONON_WITH_GSYM=true` to
  generate missing cache entries in a resource-limited background child.
  Chronon continues to use DWARF during conversion and picks up the GSYM file
  when it is ready.

### Fixed

- **Native profiling no longer preloads unwind and symbol metadata before
  sampling.** Live profiling and `dump --native` load metadata only for modules
  reached by sampled stacks or dump tracebacks. Output formats no longer charge
  profiler-side symbol-loading gaps to a sampled stack.

## 0.12.0 - 2026-08-19

### Added

- New `--native-symbols` option for `run` and `dump`. `dynsym` reads only
  exported dynamic symbols and skips debug files, `functions` resolves all
  available function names without DWARF, and `full` (the default) adds source
  files, lines, and inline frames. Lower levels use less memory. Unresolved
  frames show the module name and offset.

### Changed

- Native profiling uses less memory for symbol tables and resolved-symbol
  caches.

- Dumps load native symbols only for the images that captured stacks
  reference, so dumping large processes starts faster.

### Fixed

- Native frames from different libraries with the same file name are no
  longer combined into one profile entry.

## 0.11.0 - 2026-08-14

### Added

- **Linux perf recording with `chronon run --perf`.** Sampling is delegated to
  the kernel, producing a single CPU-time profile containing Python, native,
  and kernel frames. This is useful for CPU-bound workloads, native extensions,
  and time spent inside the kernel without Chronon's normal ptrace sampling
  loop. Use `chronon run --perf -- python3 app.py` to launch a command or
  `chronon run --perf --pid PID` to attach. Add `--subprocesses` to capture an
  entire process tree in the same profile, or `--kernel false` when kernel
  stacks are unavailable or unwanted.

  Spawned Python commands get `PYTHONPERFSUPPORT=1` automatically. Attached
  processes must already have been started with `-X perf` or
  `PYTHONPERFSUPPORT=1` for Python names to resolve; otherwise Chronon warns and
  still keeps the native and kernel stacks. Perf mode measures CPU time, so
  sleeping and blocked threads do not appear. Every local output format is
  supported, including binary captures that can be rendered later with
  `chronon replay`. Perf captures preserve target exit status and metadata
  through replay, remain cancellable during recording and replay, and report
  rate clamping and lost or filtered samples. Subprocesses running the same
  binaries share loaded debug information, keeping memory use practical for
  large process trees.

- **Linux process-memory reads can use `/proc/<pid>/mem`.** Set
  `CHRONON_MEMORY_READER=proc-mem` to avoid `process_vm_readv` when profiling
  fork-heavy applications under huge-page pressure, where `process_vm_readv`
  can force an unsafe page split in the target. The setting applies to runs,
  dumps, benchmarks, startup probes, subprocesses, and native-only capture.
  `process-vm-readv` remains the faster default, and Chronon automatically
  falls back to `proc-mem` on kernels where it is unavailable. `chronon
  benchmark` reports the reader actually in use.

- **`chronon dump --subprocesses` shows process lineage.** Descendants are
  emitted depth-first with siblings ordered by PID, keeping each process tree
  together instead of presenting a flat PID list. Each dump header shows where
  that process sits among its siblings and parents, making worker pools,
  launchers, and nested process trees easier to follow. Non-Python intermediary
  processes remain visible in the lineage even when their own stacks are
  skipped, and long paths are shortened while retaining the root and nearest
  relationships.

- GitHub releases provide fully static musl binaries for x86-64 and Arm64
  Linux, alongside the existing glibc builds. These binaries do not depend on
  the host's glibc version and are suitable for older distributions and minimal
  Linux environments where the regular release archive cannot run.

### Changed

- **`chrometrace` output is now a streaming Perfetto protobuf trace rather than
  a JSON Chrome Trace Event array.** The CLI format name and profiling workflow
  are unchanged, but consumers that parse the file directly must accept the
  protobuf encoding. The result can be opened directly in Perfetto and is
  written incrementally instead of constructing one large JSON document in
  memory. Repeated stack prefixes remain open across samples, names and
  annotations are interned, and bounded caches keep long recordings from
  growing without limit.

### Performance

- **Maximum-rate binary profiling avoids rebuilding repeated stacks.** The
  collector reuses bounded per-thread frame-table state and Python unwinding
  borrows cached code metadata instead of cloning it for every frame. This
  reduces profiler CPU usage at ordinary rates and raises the ceiling for
  high-frequency captures. The mixed Python benchmark improved from 196,945 to
  243,524 sample records per second (23.7%), with individual workloads improving
  by 7.8–29.1%.

### Fixed

- **Unknown source locations no longer appear as line `-1`.** Flamegraphs and
  collapsed stacks omit the nonexistent line, Gecko records `null`, Speedscope
  omits the field, and Pyroscope uses its standard unknown-line value. This
  removes misleading locations and prevents otherwise identical frames from
  being split by a synthetic `-1` suffix.

- **Linux sampling no longer stalls when `PTRACE_INTERRUPT` cannot immediately
  stop a thread in an uninterruptible syscall.** This commonly occurs during
  slow NFS, FUSE, or autofs operations. Chronon now tracks the queued stop and
  continues sampling other threads instead of repeatedly waiting for the
  blocked thread. When the stop eventually completes, the delayed interval is
  emitted as a compact weighted sample rather than being dropped.

- **`--syscalls` samples remain correctly attributed across delayed Linux
  stops.** Syscall state, file descriptors, and pathname arguments are captured
  while they still describe the blocked operation, then reconciled with the
  eventual real stack. Profiles no longer lose the syscall label or attach it
  to the wrong accumulated sample after a long kernel wait.

- **Hybrid profiles retain valid Python stacks after truncated native
  unwinds.** Workloads using Numba and native extensions can have incomplete
  unwind information before Chronon reaches a Python eval frame. Chronon now
  keeps the native prefix, inserts a `<truncated tail>` marker, and appends the
  still-valid Python frames instead of discarding the sample. Additional
  memory-backed unwind rules are supported, and `--show-stats` identifies
  frame-limit truncations separately.

- **Linux process-memory reads survive thread-group leader exit.** Both
  `process_vm_readv` and `proc-mem` retry through a surviving worker thread, so
  Chronon can continue profiling applications whose original main thread exits.
  Exec transitions also discard stale memory handles and rebuild symbol and
  process-image state for the replacement program.

## 0.10.0 - 2026-08-04

### Added

- Linux `--syscalls` support for `run` and `dump`. Profiles receive a synthetic
  syscall leaf frame for blocked threads, while dumps show a separate syscall
  annotation. Descriptor arguments show the file or kernel resource they
  reference, and pathname arguments are decoded when target memory is readable.

- Profiles record the host, user, pid, command line, and capture timestamp.
  `chronon run` also accepts repeatable `--label KEY=VALUE` and
  `--label-from-env [LABEL=]ENV_VAR` options. This metadata survives replay and
  merge, is available to supported viewers and the Python `Profile` API, and is
  stored in binary format version 4. Version 3 profiles remain readable.

- GitHub releases provide prebuilt `chronon` archives for Apple Silicon macOS
  and Arm64 and x86-64 Linux, plus SHA-256 checksums, a source archive, a release
  manifest, and a CycloneDX SBOM.

### Changed

- Reduced filtering overhead in the default binary collector by caching
  importlib-frame decisions. Python-heavy benchmarks improved maximum sampling
  throughput by roughly 28–30%, with smaller gains when native unwinding
  dominates the work.

### Fixed

- Collector output is written to a temporary file and atomically moved into
  place, so an interrupted or failed capture no longer leaves a truncated file
  at the requested destination.

- Locals remain associated with the correct Python frame when unsupported or
  invalid frames are omitted from a sampled stack.

- Opcode labels remain enabled for later samples after a collector reports an
  error.

- Chrome Trace output distinguishes threads waiting for the GIL from threads
  that neither hold nor requested it.

- Repaired process inspection on macOS, including command-line lookup and
  diagnostics for unavailable system limits.

- Restored native and hybrid unwinding on Arm64 Linux by handling pointer
  authentication masks and frame-pointer stack transitions correctly.

- Hybrid unwinding now follows the Python runtime selected during attach on
  macOS and in processes with duplicate `libpython` images, including renamed
  Python executables.

## 0.9.1 - 2026-07-24

### Fixed

- **Process-inspection failures now retain their underlying causes and provide
  actionable diagnostics.** Permission errors include ptrace guidance for
  Linux and Docker, while missing or malformed core files report the primary
  failure consistently across Python, hybrid, and native-only modes.

## 0.9.0 - 2026-07-22

### Added

- **`chronon run -f pyroscope` streams profiles directly to Grafana
  Pyroscope.** The exporter validates the server before attaching, uploads
  bounded pprof windows with retries and shutdown flushing, and supports
  service names, static labels, labels read from each target's environment,
  tenant IDs, custom headers, and basic or bearer authentication. Pyroscope
  settings propagate to recursively profiled subprocesses without putting
  credentials in child command lines.
- **A run can produce a local profile and a Pyroscope stream from the same
  samples.** Repeat `--format`, for example `-f flamegraph -f pyroscope`;
  Chronon accepts one local format alongside the remote stream and reports
  the outcome of each collector independently.
- **`chronon replay -f binary` can rewrite or merge binary profiles.** Merged
  output preserves process IDs, timestamps, Python version, and sampling
  interval metadata, and `--merge-downsample` adjusts the stored interval.
  Binary merges reject inputs from different Python versions because the
  output header can describe only one runtime.
- **Merged subprocess runs now support live control snapshots.** A `snapshot`
  sent to a `--subprocesses --merge` session fans out through the process tree
  and produces one sequenced merged profile without stopping collection.
- **`chronon run --show-stats --stats-format json`** emits machine-readable
  sampling, unwinder, cache, impact, and failed-sample statistics.
- **`chronon dump` accepts a bare PID** (`chronon dump 1234`) as shorthand for
  `--pid 1234`, and live and core-file dump headers include the target command
  line when the platform exposes it.
- **The Python API supports open-ended and configurable binary recordings.**
  `profile_process(duration_secs=None)` records until cancellation or target
  exit, `compression=` controls zstd output, and `profile_self()` accepts the
  same duration and compression controls and exposes its completed `result`.
  Recorded `Sample` objects expose `process_id`, and `Frame` objects expose
  `is_native`.
- Chronon warns before profiling to a path on NFS, where streaming spool
  writes can otherwise make sampling unexpectedly slow.

### Changed

- **`--quiet` now leaves only warnings and errors.** Progress, status, and
  final profile and subprocess summaries are all suppressed.
- **CPython support is explicitly validated through 3.15.** The Python
  bindings and hybrid native-stack evaluation-frame recognition now support
  CPython 3.15, including free-threaded builds; later interpreter layouts are
  rejected until they have been validated instead of being assumed compatible.
- **`chronon dump --locals=verbose` uses large but finite safety limits.** It
  still includes dunder and interpreter bookkeeping attributes and raises the
  normal breadth and value limits substantially, while bounding pathological
  or corrupt object graphs and retaining the depth limit.
- **Locals truncation is reported consistently across value shapes.** Clipped
  names and scalars and omitted container or object entries retain their
  omission metadata through CLI rendering and show a counted `...(+N)` marker
  whenever the source size is known.
- **Profiler-impact statistics use cumulative per-thread stop time.** The
  target-stopped percentage can exceed 100% on multithreaded targets instead
  of being clamped to wall time, reflecting the quantity being measured.
- **Recorded-profile metadata is more explicit in the Python API.**
  `Profile.sample_interval_us` can be `None` when an input does not specify an
  interval, and statement end positions and columns are populated only when
  opcode capture is enabled.
- **The public Rust crates now use structured process, capture, frame, and
  error types.** Process-facing APIs use typed PIDs, stack iteration uses the
  structured frame list, and low-level errors retain their sources. Native
  unwinding and binary compression are now unconditional build capabilities
  rather than Cargo features.
- Linux native thread discovery now scans `/proc/<pid>/task` at a bounded
  cadence and explicitly seizes discovered threads. This makes ownership and
  shutdown deterministic, but threads that exist for less than one discovery
  interval may not be sampled.

### Fixed

- **Prevented stale or incorrect Python stacks when CPython reuses memory.**
  Frame-cache hits now validate CPython's frame-pop sequence, including the
  Python 3.15 layout, and Python 3.12 code-object generation changes invalidate
  cached names and line tables.
- **Restored native unwinding and symbols for page-rounded split ELF
  mappings.** Legitimate rounded mapping tails now resolve to their load
  segment, core files use the target page size, and transient missing image
  bases no longer poison the symbol cache with permanent `<unknown>` frames.
- Runtime discovery skips uninitialized duplicate `libpython` mappings and
  continues looking for the live interpreter instead of failing the attach.
- `chronon run` now follows macOS dyld, framework-Python, native-launcher, and
  wrapper transitions more reliably, and treats an initially unclassifiable
  wrapper as advisory rather than rejecting the launch.
- Fixed startup and shutdown hangs under load: traced-startup handoff waits
  long enough for a real detach stop, profiling a direct parent no longer
  deadlocks on a shared stderr pipe, and Linux thread creation racing process
  exit no longer leaves an unseen ptrace stop behind.
- Torn or freed code objects containing embedded NULs are rejected instead of
  producing garbage function names or filenames in exported profiles.
- Replay refuses an output path that refers to one of its inputs, including
  through a hard link, rather than truncating the source profile.
- `chronon dump --native-only` now rejects the Python-only `--locals` and
  `--opcodes` options during argument parsing.

## 0.8.0 - 2026-06-22

### Changed

- **`chronon dump --locals` now shows module-level bindings.** Frames
  without fast-local names, such as top-level `<module>` execution,
  fall back to the frame locals mapping; when that mapping is the
  globals dict, the dump labels the section `Globals:` instead of
  silently showing no locals. Dict-backed frame mappings (modules,
  class bodies) are rendered the same way as fast locals.
- **`chronon dump --locals` reports how much it elided.** When a value
  is truncated to fit the display width, the dump now appends the count
  of characters dropped (e.g. `... (+1423 chars)`) instead of a bare
  ellipsis, so it's clear whether a string was clipped by a few
  characters or by kilobytes.

### Fixed

- **Idle processes dump the main thread first.** Threads were ordered
  purely by activity rank, so a fully idle process (every thread tied
  at the same rank) came out in whatever order the unwinder happened
  to enumerate them, usually burying the main thread. Ties are now
  broken in favour of the primary thread (the one whose TID matches
  the process PID on Linux); active threads still sort ahead of an
  idle primary, so this only changes ordering when the tie already
  existed.
- **Python frame columns are 1-based in the display.** Frames are
  tracked internally with 0-based columns, but editors number columns
  from 1; the displayed column was off by one against what an editor
  shows.

### Performance

The sampling loop issues 1e5 to 5e5 small reads per second, so this
release concentrates on cutting per-sample allocation, syscalls, and
redundant bookkeeping in native unwinding and the Python hot path.

- The release binary builds with `lto = "thin"` and
  `codegen-units = 1` so the per-frame hot path can inline across the
  `chronon-process` → `chronon-unwind` → `chronon-python-engine`
  crate boundary it crosses on every read, and installs mimalloc as
  the binary's global allocator (set in `src/main.rs`, so the
  maturin-built `chronon-py` wheel is unaffected). Together these
  account for about -10% per sample on a hybrid native+Python target.
- Per-sample scratch buffers are reused instead of reallocated: the
  interpreter-state scratch buffer is kept across samples, Linux stack
  captures and native symbolization reuse caller-owned buffers, and
  `read_memory_into()` lets hot callers fill a buffer they own.
- Native unwinding uses fast (non-cryptographic) hash maps in its hot
  paths, shards the Framehop rule caches, memoizes the module ranges
  Framehop has already attempted, and shares native symbols by
  reference rather than cloning them per frame.
- Hidden Python-runtime native frames are prefiltered and importlib
  frame filtering is memoized, so frames destined to be dropped don't
  pay full symbolization. Native unwind statistics are batched rather
  than updated per frame.
- Python-side reads use array-backed remote views and move speculative
  snapshots by value; partial frame-cache misses snapshot the stack
  chunk instead of re-reading it. Per-sample writes are skipped when
  nothing changed: unchanged tstate predictions aren't written back,
  and seen-thread tracking (now a three-state enum) only inserts in the
  hot path when it has to. Frame counting is skipped entirely when
  `--locals` is disabled.

## 0.7.1 - 2026-06-04

### Fixed

- **`chronon dump` against an unsupported Python version regains its
  specific diagnostic.** The non-Python branch of `dump_live_pid`
  was unconditionally emitting the generic "not a Python process,
  retry with `--native`" message, hiding the more useful
  diagnostic that runtime detection had already produced: the
  target is Python, just a version chronon can't unwind (e.g.
  CPython 3.11). The unsupported-runtime path now fires first and
  surfaces the version-specific message; the native-stacks
  suggestion is reserved for targets that really aren't Python.

## 0.7.0 - 2026-06-03

### Added

- **`chronon dump --subprocesses`** dumps a process and every
  transitive descendant in one shot, one stack dump per process.
  By default only Python descendants are dumped (non-Python children
  are skipped quietly); combine with `--native` or `--native-only` to
  dump every process in the tree. Discovery is a single instantaneous
  snapshot (no polling), and a trailing `Subprocess dump: N dumped,
  M skipped, K failed` summary reports the sweep. Descendants are
  best-effort: a child that has exited or can't be attached is
  skipped or warned about without aborting the rest. Under
  `--subprocesses` the `--pid` target itself may be non-Python
  (a shell wrapper, supervisor, or launcher): Chronon warns once and
  carries on with whatever Python descendants exist, instead of
  aborting as it would for a bare `chronon dump --pid`. Cannot be
  combined with `--core`.
- **`chronon dump --locals=verbose`** keeps the existing `--locals`
  as the normal filtered display and adds a verbose mode that emits
  every interpreter bookkeeping attribute (dunders, slots, internal
  refs) without elision or attribute caps. Useful when the thing
  being investigated is the interpreter state itself rather than
  user data.

### Changed

- **`chronon dump --locals` now expands user object attributes.**
  Instance dictionaries, split-key dicts, and slotted classes
  (walked across the MRO) are emitted as `attr=value` pairs instead
  of opaque object summaries, so a custom class shows the state
  users actually want to see. Generic object attribute counts are
  capped with an explicit overflow marker so an instance with
  hundreds of attributes doesn't drown the dump, and dunder
  attributes are hidden by default (surface them with
  `--locals=verbose`). `pathlib.Path` and `pathlib.PurePath` keep
  their normal Python repr instead of exposing the internal slot
  layout. Renderer caches are reused across locals in the same
  frame, so shared types and repeated objects don't repeat remote
  reads.

### Fixed

- **Chronon now profiles through deleted shared libraries.** When a
  `.so` is unlinked from disk but its pages are still mapped (the
  normal state of any service mid-deploy or mid-upgrade as old
  workers drain through their last requests; dlopen'd temp libraries
  that unlink themselves, as in PyInstaller and pex/par runfiles; or
  forensics on a process that outlived its files), Chronon used to
  fall back to `<unknown>` for native frames, and a deleted
  libpython broke both Python detection and the hybrid Python+native
  merge outright. Three recovery paths now read the data back out of
  the still-mapped image: `.eh_frame` for unwinding,
  `.note.gnu.build-id` to look up debug info (or `.dynsym` for
  exported names when no debug file is available), and a scan for
  the `b"xdebugpy"` initialization cookie to find `_PyRuntime` when
  libpython's section offsets are gone. Each path fires only when
  the on-disk read fails, so present files are unaffected. Works for
  both PIE and non-PIE binaries.
- **"No interpreter state" now self-diagnoses.** When `chronon dump`
  attached to a process whose `_PyRuntime` was mapped but never
  initialized (Python under construction, post-fork before
  reinitialization, embedded interpreter not yet started), the error
  was a bare one-liner with no follow-up. It now carries the chosen
  `_PyRuntime` address, which cookie variant matched, and the
  `inner_initialized` / `core_initialized` / `initialized` /
  `finalizing` fields whose all-zero state is the smoking gun for
  "Py_Initialize never ran". The diagnostic libpython-mapping dump
  also fires on attach and init failures now, not just on the early
  "not Python" branch.
- **Permission denials now surface as permission denials, not "not
  Python".** On macOS without sudo and on Linux with restrictive
  `ptrace_scope`, the startup probe was reporting "did not expose a
  supported Python runtime" when the actual problem was the kernel
  refusing memory reads. Three layers were swallowing the EPERM: the
  mapped-region walker treated any non-success as end-of-walk, the
  macOS map search continued past failed header reads, and cookie
  validation folded every read failure into "cookie mismatch". The
  full set of `mach_vm` denial codes
  (`KERN_PROTECTION_FAILURE`, `KERN_NO_ACCESS`, `KERN_CODESIGN_ERROR`,
  `KERN_INVALID_TASK`, `KERN_FAILURE`) now translates to `EACCES`,
  so the existing permission-denied diagnostic (with the `sudo` /
  entitlement hint) fires the way it already did on the attach path.
- **`chronon run` rejects unknown flags before `--`.** A typo like
  `chronon run --bogus -- python script.py` used to slip past the
  parser and reach exec as a baffling `"No such file or directory:
  --bogus"`. The trailing command argument no longer accepts
  hyphen-prefixed tokens as positional values, so clap rejects
  unknown options with its standard suggestion. `chronon run python
  -c '...'` and `chronon run --native -- python -c '...'` keep
  working.

## 0.6.0 - 2026-05-27

### Changed

- **Startup flamegraphs now show which import is slow by default.**
  `chronon run` and `chronon dump` now bracket each importlib region
  with a synthetic `<import foo.bar>` frame naming the module being
  loaded, and drop the underlying `_find_and_load_unlocked` /
  `_gcd_import` / `_call_with_frames_removed` tower. A startup-heavy
  flamegraph that used to be an indistinguishable wall of identical
  bootstrap stacks is now collapsed into one labelled frame per
  import, so the slow import is immediately obvious. Pass
  `--show-importlib` for the raw bootstrap view if you are debugging
  the import machinery itself.
- **`chronon replay --hide-importlib`** drops importlib bootstrap
  frames from a binary capture at replay time. Useful when the binary
  was captured with `--show-importlib`; under the default capture,
  the bootstrap frames are already gone and this flag is a no-op.
- **`--rate` is per captured thread, not aggregated across the
  process.** This was always the implementation behaviour; the help
  text, README, and concept docs now say so, and the live progress
  line speaks the same language: `samples` is now `records`,
  `iterations` is `passes`, `failed samples` is `failed attempts`.
  Achieved-rate readouts gain a decimal place (`12.345 kHz`) so
  sub-Hz drift around the requested rate is actually visible.

### Fixed

- **`chronon run` swallowed the child exit code on traced-startup
  and native flows.** The 0.5.0 fix only covered the
  `std::process::Child::wait` path; under ptrace-based startup (the
  default for `chronon run`) the wait status was reaped by the
  unwinder's detach and never made it back to the wrapper. The
  terminal status is now recorded on the process controller and
  handed back through detach, so spawned runs return the child's real
  exit code across plain, blocking, `--native`, and `--native-only`
  modes.
- **`chronon run` on a permission-denied target reported a generic
  startup timeout.** The startup probe now remembers the first
  `EACCES` it sees while polling for Python, and on timeout surfaces
  the same permission-denied diagnostic (with the `sudo` /
  `ptrace_scope` hint) that the attach path already used.
- **Speedscope opened the wrong profile by default for multi-threaded
  captures.** The viewer now lands on the Linux main thread (matched
  by `tid == pid`) instead of whichever profile sorted first,
  matching what Gecko already did. Chrometrace gives the main thread
  the same sort priority so trace viewers place it above worker
  threads.

## 0.5.0 - 2026-05-21

### Added

- **Follow Python forked from non-Python wrappers.** Shell scripts that
  background Python with `python & wait` instead of `exec python` used
  to leave `chronon run` staring at `/bin/sh` and giving up with "not
  a Python interpreter." The startup probe now scans the wrapper's
  direct children every 10 ms and promotes the lone Python child as
  the real target. Wrappers that fork more than one Python child are
  rejected loudly with a pointer to `chronon run --pid`, since picking
  one heuristically would be silently wrong half the time. Shutdown
  handles the three ways the wrapper might leave: still waiting on the
  child, already exited and orphaned Python to init, or dying with the
  child.
- **`--source-context N`** on `chronon dump`, showing up to 10 numbered
  source lines around each frame's active line, with `>` on the
  executing line and the targeted column span underlined.

### Changed

- **CLI duration flags now accept time units.** `--duration`,
  `--poll-interval`, `--startup-timeout`, and `benchmark --duration`
  understand suffixes like `ms`, `s`, `m`, `h` (plus `us`/`ns` for the
  curious), so `chronon run -d 1.5m --poll-interval 250ms ...` does the
  obvious thing instead of guessing which flag wants seconds and which
  wants milliseconds. Bare numbers keep their old meaning (`-d 30` is
  seconds, `--poll-interval 500` is milliseconds), so existing
  invocations don't need to change.
- **`--rate` accepts decimals.** `chronon run -r 12.3k` now lands
  between 10k and 100k Hz without making you do the arithmetic. The
  parser still rejects `inf`/`nan`/`1e9` so f64's looser grammar
  doesn't slip through, and the final value is floored to whole Hz.
- **`chronon dump` output rework.** The tree connectors are gone —
  frames are separated by blank lines with an explicit `Frame N`
  header. The `→` between function and file is now `@`, and the
  `:9-21` column range no longer dominates the location. `--opcodes`
  is opt-in (was always on) and the marker is now `opcode:CALL`
  instead of bare `CALL`. Locals are token-colored (strings green,
  numbers yellow, `None`/`True`/`False` magenta, dict keys cyan,
  brackets blue, `<Type at 0x...>` italic-dim) and short argument
  lists collapse to one line.

### Fixed

- **`chronon run` reported exit 0 for crashed children.** The wrapper
  was confidently claiming success while the profiled process died.
  CI pipelines now get the real exit status: natural exits propagate
  the child's code, signals map to 128+signum per shell convention,
  and force-killed children stay silent because that mess is ours.
- **Unwritable output paths failed after 30 seconds of profiling**
  instead of up front. The writability check now runs before the
  sampling loop, so a typo in `-o` fails immediately with a clear
  diagnostic. Subprocess-spool mode is exempt since the collector
  writes to a derived path.
- **Integers above `2**60` rendered as `0` in `chronon dump`.** The
  PyLong reader only fetched the first inline digit; multi-digit
  longs now read the full flexible array.
- **Floats dropped the trailing `.0` and shouted `NaN`.** Output now
  follows Python's `repr()` (`1.0`, lowercase `nan`, `inf`).
- **Non-empty containers at the dump depth limit rendered as `{}`,**
  indistinguishable from an actually-empty dict. They now show the
  `...` truncation marker.
- **String locals could smuggle ANSI escapes, BEL, and NUL into the
  terminal.** Strings now hex-escape control bytes, matching how
  `bytes` already rendered.
- **String locals still smuggled non-ASCII evil codepoints into the
  terminal** — C1 controls (U+009B = 8-bit CSI), BiDi overrides
  (Trojan source), line/paragraph separators, zero-width chars, and
  BOM all rendered raw. Now escaped as `\xNN` / `\uNNNN` /
  `\UNNNNNNNN`, matching `repr()` in the profiled Python.
- **`RUST_LOG=debug` output silently discarded on `chronon dump`.**
  The tracing subscriber was writing to stdout, which the dump command
  wraps in a buffered writer that never flushed before
  `process::exit`. Logs now go to stderr.
- **`chronon dump -p <pid>` against a process you don't own reported
  "not running Python — retry with --native"** when the real problem
  was `EACCES`. The Python check now surfaces permission errors
  through the existing target-pid diagnostic, which already knew to
  suggest `sudo`.
- **Attach to processes with duplicate libpython mappings** (`ctypes`
  dlopen, or application code mmap'ing the file directly). The runtime
  search now validates each candidate against the `b"xdebugpy"` cookie
  and skips uninitialised duplicates instead of latching onto the first
  filename match. Mirrors CPython gh-144563.
### Performance

- Live Python sampling reads interpreter state, thread state, and the
  predicted current frame in a single vectored call per sample
  instead of one syscall apiece, and asks for only the bytes it
  actually consumes.
- Cold-start module discovery skips reading symbol and relocation
  sections, cutting per-library I/O from megabytes to kilobytes —
  large native dependency trees (CPython's ~40 extensions, scientific
  Python stacks) attach noticeably faster.
- Partial Python frame-cache hits no longer clone the cached caller
  frames into a fresh `Vec` every sample; the cached tail stays
  shared.
- Redundant per-sample writes back to the target's
  `last_profiled_frame` are skipped when the cache marker already
  matches.

## 0.4.0 - 2026-05-06

### Added

- **Merged subprocess capture and replay.** `chronon run --subprocesses
  --merge` now writes a per-run bundle of binary spools that finalizes
  into Gecko, Speedscope, or Chrometrace once the session ends, with a
  clear warning when the bundle has no replayable samples. `chronon
  replay --merge` accepts multiple `.bin`/`.chronon` inputs (or
  directories) and streams them through one collector in global
  timestamp order, sharing frame interners and keeping process IDs
  distinct across input groups. Inputs with mismatched sample intervals
  are rejected up front so merged outputs stay coherent.
- **`--merge-downsample N`** for merged `run` and `replay` output —
  keeps every Nth logical sample per process so one busy process can't
  distort another's stack shape.
- **`--startup-method {trace-exec,poll,direct}`** for `chronon run`,
  choosing how to wait for spawned Python targets to be ready. Replaces
  the previous yes/no `--no-trace-exec` flag and treats `--native-only`
  as a peer strategy rather than a special case.
- **`--no-cache`** for `run` and `dump`, disabling the Python frame
  cache for A/B comparison or reproducing cache-only bugs. Subprocess
  captures inherit the setting from their parent.

### Changed

- **Activity-sorted `chronon dump`.** Threads are now ordered GIL
  holder → on-CPU → GIL waiters → exception → idle, so `dump | head`
  shows the thread doing the work instead of half a dozen idle Jupyter
  workers.
- **Quieter live progress line.** "errors" is now reported as "failed
  samples" to match the wording used elsewhere, and the `@ <rate>`
  fragment is hidden unless `--show-stats` is passed.

### Fixed

- **`libpython` frames in `--native-only`.** The runtime-frame filter
  was meant for hybrid mode and was leaving native-only stacks empty;
  it is now restricted to plain `--native`.
- **First sample fires on entry.** The sample loop used to wait one
  full sampling interval before its first read — at the 25 Hz default
  that was a 40 ms head start, long enough to miss instant Jupyter
  cells or sub-interval scripts entirely. The first deadline is now
  the start time itself; cadence from the second sample onward is
  unchanged.
- Speedscope `endValue` was being truncated, distorting timeline
  scaling.
- Native flame graphs no longer split a single function across every
  return address that landed in it — speedscope and chrometrace cache
  keys now hash on string content rather than `Rc` pointer identity,
  and the native variant no longer mixes the in-function offset into
  the key. (For C/C++ workloads this means recurring frames like
  `dgemm_otcopy_ZEN` actually merge into one bar instead of N
  near-identical neighbours.)
- The cache partial-hit fallback no longer emits a duplicate of the
  matched frame (which was then poisoning the cache and re-emerging
  on every subsequent partial hit until eviction).
- The "wrote profile" success line is now emitted once per run from a
  single helper, fixing two bugs: speedscope under `--quiet` was
  printing two success lines, and a zero-sample run would still
  announce a profile path even though the collector had deleted (or
  never written) the file.
- `chronon` no longer panics with a broken pipe when its stdout is
  closed mid-write (e.g. `chronon dump | head`); it exits cleanly per
  Unix convention.
- Spawned targets that fork grandchildren are reaped when the target
  is killed.
- macOS build restored after upstream churn (dyld cache lifetimes and
  refresh state).
- debuginfod over HTTPS now trusts system CAs from `/etc/ssl/certs`, allowing
  servers that use locally installed certificate authorities.

### Performance

- Live native unwinding loads modules on demand, reuses ELF metadata
  across module refreshes, avoids copying Linux unwind sections, and
  uses binary lookup for core-file modules. Module symbol metadata is
  now keyed by changed path so refreshes don't re-walk identical files.

### Documentation

- Removed the "Coming Soon" banner and polished the documentation navigation.
- Various rendering and copy fixes: caching/streaming sections, the
  flamegraph embed border, "Target Rate (Hz)" axis label clipping,
  and other Zensical-themed touch-ups.

## 0.3.1 - 2026-04-24

### Added

- Syslog usage telemetry.

## 0.3.0 - 2026-04-23

### Added

- `--full-filenames` flag on `run` and `replay` for full path output.
- Quiet mode for `chronon run`.
- Streamed Speedscope and Gecko merged replay from disk.
- Native source metadata in `dump` and exported formats.
- CLI explanation of native/Python merge alignment failures, with
  causes carried into exported formats.

### Changed

- Default sampling rate is now 100 Hz, matching `py-spy`.
- Process identity and repeated runs are preserved in binary replay.
- Replay progress is sent to stderr.
- Chronon log output simplified and categorized.
- Subprocess attach and shutdown reporting improved.

### Fixed

- Python 3.15 debug offset sizing.
- Frozen `importlib` frames are skipped in flamegraph aggregation.

### Documentation

- Project, CLI, Python API, and internals documentation refreshed.

## 0.2.1 - 2026-03-30

### Added

- Native-only threads exposed in `dump` and the sampler API.
- Profiler impact statistics measured and shown.
- CLI-tunable native unwind limits.

### Changed

- Python API split out and Python tooling modernized.
- CLI thread selection honored during unwinder initialization.

### Fixed

- Hybrid core unwinding for native-only threads.

## 0.2.0 - 2026-03-24

First stable release.

## 0.1.0 - 2026-02-11

Initial release.

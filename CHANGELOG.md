# Changelog

All notable changes to Chronon are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This file records the changes in each release.

## [Unreleased]

### Changed

- **CLI duration flags now accept time units.** `--duration`,
  `--poll-interval`, `--startup-timeout`, and `benchmark --duration`
  understand suffixes like `ms`, `s`, `m`, `h` (plus `us`/`ns` for the
  curious), so `chronon run -d 1.5m --poll-interval 250ms ...` does the
  obvious thing instead of guessing which flag wants seconds and which
  wants milliseconds. Bare numbers keep their old meaning (`-d 30` is
  seconds, `--poll-interval 500` is milliseconds), so existing
  invocations don't need to change.

### Fixed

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
  wraps in a buffered writer. Because `fatal_with` exits via
  `process::exit`, the buffer's `Drop` never ran and all log output was
  lost. Logs now go to stderr.

- **Attach to processes with duplicate libpython mappings** (`ctypes`
  dlopen, or application code mmap'ing the file directly). The runtime
  search now validates each candidate against the `b"xdebugpy"` cookie
  and skips uninitialised duplicates instead of latching onto the first
  filename match. Mirrors CPython gh-144563.

## [0.4.0] - 2026-05-06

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
- debuginfod over HTTPS now trusts system CAs from `/etc/ssl/certs`,
  allowing HTTPS connections with system certificate authorities.

### Performance

- Live native unwinding loads modules on demand, reuses ELF metadata
  across module refreshes, avoids copying Linux unwind sections, and
  uses binary lookup for core-file modules. Module symbol metadata is
  now keyed by changed path so refreshes don't re-walk identical files.

### Documentation

- Removed the "Coming Soon" banner; added an "Ask in Slack" pill on
  every page pointing at the new `#chronon` channel.
- Various rendering and copy fixes: caching/streaming sections, the
  flamegraph embed border, "Target Rate (Hz)" axis label clipping,
  and other Zensical-themed touch-ups.

## [0.3.1] - 2026-04-24

### Added

- Syslog usage telemetry.

## [0.3.0] - 2026-04-23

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

## [0.2.1] - 2026-03-30

### Added

- Native-only threads exposed in `dump` and the sampler API.
- Profiler impact statistics measured and shown.
- CLI-tunable native unwind limits.

### Changed

- Python API split out and Python tooling modernized.
- CLI thread selection honored during unwinder initialization.

### Fixed

- Hybrid core unwinding for native-only threads.

## [0.2.0] - 2026-03-24

First stable release.

## [0.1.0] - 2026-02-11

Initial release.

[0.4.0]: https://github.com/hudson-trading/chronon/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/hudson-trading/chronon/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/hudson-trading/chronon/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/hudson-trading/chronon/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/hudson-trading/chronon/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/hudson-trading/chronon/releases/tag/v0.1.0

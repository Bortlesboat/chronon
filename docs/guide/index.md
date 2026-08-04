# User Guide

Chronon is a high-performance sampling profiler for Python applications.
It attaches to running processes from the outside and reads stack traces
directly from process memory, without injecting code, installing agents, or
restarting anything. Because observation happens externally, the profiled
application runs at full speed and is unaware it is being watched.

Chronon is written in Rust and supports upstream CPython 3.13 through 3.15 on
Linux and macOS, including free-threaded builds. CPython 3.12 requires
Chronon's debug-offset patch.


## Quick start

Profile a data pipeline and generate a flamegraph:

```bash
chronon run -- python3 pipeline.py
```

Attach to a running process for 30 seconds:

```bash
chronon run --pid 12345 --duration 30
```

Get an instant stack dump of all threads:

```bash
chronon dump --pid 12345
```

Open the resulting `.svg` file in any web browser for an interactive
visualization where you can click to zoom into specific call paths.


## What's in this section

This section follows the [Diataxis](https://diataxis.fr/) framework.
Each page has a different purpose:

- **[Tutorial](tutorial.md)**; A hands-on, start-to-finish walkthrough.
  You will install Chronon, profile a real program, read the flamegraph,
  try CPU mode, attach to a running process, take a stack dump, and
  choose an output format. Start here if you have never used Chronon
  before.

- **[How-To Guides](how-to.md)**; Task-oriented recipes. Each one
  addresses a specific goal: profile in CPU mode, identify GIL
  contention, capture hybrid native stacks, profile subprocesses,
  use the control channel for runtime commands, analyze a core dump,
  set up platform permissions, and more. Jump to whichever recipe
  matches your situation.

- **[Concepts](concepts.md)**; Background reading that makes the rest
  click. Covers sampling profiling, profiling modes and thread state,
  flamegraph anatomy, output formats, native stack unwinding, blocking
  vs non-blocking sampling, runtime control channels, subprocess
  orchestration, and core dump analysis.

- **[CLI Reference](cli-reference.md)**; Complete command and option
  reference for all four subcommands (`run`, `dump`, `replay`, `benchmark`).
  Includes every flag, its default, and usage examples.

Implementation details live in the
**[How Chronon Works](../internals/index.md)** section: a high-level
architecture overview followed by subsystem-level design and
implementation details.

For programmatic profiling and analysis from Python code, see the
**[Python API](../python-api/index.md)** section.

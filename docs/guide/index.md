# User Guide

Chronon is a high-performance sampling profiler for Python applications.
It attaches to active processes and reads stack traces directly from their memory.
The target needs no code changes, agents, or restart.
The default Python capture does not suspend target threads.
Native capture and `--blocking` suspend target threads during capture.
Profiler overhead depends on the options and sample rate.

Chronon is written in Rust and supports upstream CPython 3.13 through 3.15 on
Linux and macOS. It also supports free-threaded builds. CPython 3.12 requires
Chronon's debug-offset patch.


## Quick start

Profile a data pipeline and generate a flamegraph:

```bash
chronon run -- python3 pipeline.py
```

Attach to an active process for 30 seconds:

```bash
chronon run --pid 12345 --duration 30
```

Get an instant stack dump of all threads:

```bash
chronon dump --pid 12345
```

Open the `.svg` output file in a browser.
Click a frame to zoom into its call path.


## What's in this section

This section follows the [Diataxis](https://diataxis.fr/) framework.
Each page has a different purpose:

- **[Tutorial](tutorial.md)**: A hands-on, start-to-finish walkthrough.
  Install Chronon and capture your first profile.
  Then read the flamegraph, try CPU mode, attach to a process, and inspect a stack dump.
  Start here if you are new to Chronon.

- **[How-To Guides](how-to.md)**: Task-oriented recipes. Each one
  addresses a specific goal, such as CPU analysis, GIL contention, native stacks, or subprocess capture.
  Other recipes cover JIT code, subinterpreters, containers, thread names, pprof, Pyroscope, session control, and core dumps.
  Select the recipe that matches your task.

- **[Concepts](concepts.md)**: Explanations of samples, thread state, flamegraphs, and output formats.
  This page also explains native stacks, blocking mode, control channels, subprocess capture, and core dumps.

- **[CLI Reference](cli-reference.md)**: Complete command and option
  reference for all three subcommands (`run`, `dump`, `replay`).
  Includes every flag, its default, and usage examples.

- **[LLM Support](llm-support.md)**: Install `chronon-query` and its agent skill.
  Ask an agent to find hot frames, inspect call paths, and compare time ranges
  with evidence from JSON queries.

Implementation details live in the
**[How Chronon Works](../internals/index.md)** section: a high-level
architecture overview followed by subsystem-level design and
implementation details.

For programmatic profiling and analysis from Python code, see the
**[Python API](../python-api/index.md)** section.

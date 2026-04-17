# Jupyter Integration

Chronon provides a `%%profile` cell magic for Jupyter notebooks and
IPython. It profiles cell code and displays an interactive heatmap
visualization inline, without leaving the notebook. No output files to
manage, no context switching to a terminal; write code, profile it,
read the results, all in the same place.

This page walks through everything you need to use the Jupyter
integration effectively, from first setup to advanced workflows.


## Setup and installation

Install Chronon with the Jupyter extra to pull in IPython as a
dependency:

```bash
pip install chronon[jupyter]
```

If you already have IPython or Jupyter installed in your environment,
plain `pip install chronon` is sufficient; the extension only
requires IPython's magic system, which you already have.

!!! tip "Virtual environments"

    If you're running JupyterLab or Notebook from one environment but
    using a kernel from another, install Chronon into the **kernel's**
    environment, not the server's. The extension runs inside the kernel
    process.

Load the extension in a notebook cell:

```python
%load_ext chronon
```

You only need to run this once per kernel session. If you restart the
kernel, run it again. That's it; you now have access to the
`%%profile` cell magic.

!!! note "Permissions"

    The `%%profile` magic profiles the kernel process by attaching to
    it with `ptrace` (Linux) or `task_for_pid` (macOS). This requires
    the same permissions as the CLI. If you get "Permission denied"
    errors, see
    [Platform permissions](../guide/how-to.md#how-to-set-up-platform-permissions)
    for the one-time setup.


## Your first `%%profile`

Add `%%profile` as the very first line of any cell to profile its code:

```python
%%profile
import hashlib

def compute(n=200_000):
    for i in range(n):
        hashlib.sha256(str(i).encode()).hexdigest()

compute()
```

When you run this cell, here is what happens behind the scenes:

1. Chronon compiles your cell code and starts profiling the current
   kernel process.
2. The cell code executes in-process, in your notebook's namespace.
3. When execution finishes (or the duration limit is hit), sampling
   stops.
4. The results are rendered as an interactive HTML heatmap displayed
   inline below the cell.

Because the code runs in-process, it has full access to your notebook's
variables, imports, and state — just like a normal cell.

!!! tip "The cell must do enough work"

    If your code finishes in a few milliseconds, the profiler may not
    collect enough samples for a meaningful display. As a rule of thumb,
    aim for code that runs for at least 100 ms. If you see "0 samples
    collected," increase the iteration count or the data size.


## Magic arguments

The `%%profile` magic accepts options on the first line, before your
code begins:

```python
%%profile --duration 15 --mode cpu --native
# your code here
```

| Argument | Short | Default | Description |
|----------|-------|---------|-------------|
| `--duration` | `-d` | `30` | Maximum profiling duration in seconds. Profiling stops when the cell finishes or the duration expires, whichever comes first. |
| `--interval` | `-i` | `100` | Sample interval in microseconds. Lower values give finer resolution but higher overhead. |
| `--mode` | `-m` | `wall` | Sampling mode: `wall`, `cpu`, `gil`, or `exception`. |
| `--native` | | off | Enable native (C extension) stack unwinding. |
| `--blocking` | | off | Use blocking mode for atomic sampling. |
| `--opcodes` | | off | Capture bytecode opcodes for instruction-level detail. |
| `--output` | `-o` | | Save the binary profile to a file for later analysis. |

Arguments follow standard CLI conventions. You can combine short forms:

```python
%%profile -d 10 -m cpu -i 50
# fast, CPU-focused profiling with 50us intervals
```


## Understanding the heatmap output

The heatmap is the centerpiece of the Jupyter integration. It renders
your source code with line-by-line timing information overlaid,
making hotspots immediately visible.

### Color scale

Each line is highlighted with a color that ranges from **gray** (cold,
negligible time) through **yellow** and **orange** to **red** (hot,
significant time). The color is relative to the hottest line in the
profile; a line that consumes 50% of total time will be bright red,
while a line consuming 0.1% will be barely tinted.

You can scan the heatmap visually without reading any numbers. The red
lines are the ones worth investigating.

### Percentage and time columns

To the left of each source line, you will see:

- **Percentage**: What fraction of total profiling time this line is
  responsible for (e.g., `42.3%`).
- **Time**: The absolute duration in appropriate units; microseconds
  for fast lines, milliseconds or seconds for slow ones.
- **Bar**: A proportional horizontal bar that gives you a quick visual
  sense of relative cost without reading numbers.

Lines with zero samples show no annotation, keeping the display clean.

### Cumulative vs Self time

The toolbar at the top of the heatmap lets you toggle between two views:

=== "Cumulative (default)"

    Each line's time **includes** time spent in functions that line
    calls. A line that calls `np.sort(data)` will show the full time
    spent inside `np.sort`, including all the C code underneath.

    Use cumulative view to answer: "which lines are responsible for the
    most wall-clock time, including everything they trigger?"

=== "Self"

    Each line's time **excludes** callees. Only time spent executing
    the line itself (the leaf of the stack) is counted. A `for` loop
    header might show zero self time if all work happens inside the
    loop body's function calls.

    Use self view to answer: "where is the CPU actually spending time
    in *this* code, not in functions it calls?"

When hunting for optimization targets, start with **cumulative** to
find the expensive call sites, then switch to **self** to see if the
cost is in the calling code or buried in a callee.

### Runtime stats bars

At the top of the heatmap, you will see a set of progress bars showing
aggregated runtime statistics across all samples:

| Bar | Meaning |
|-----|---------|
| **GIL** | Percentage of samples where the thread held the global interpreter lock. |
| **CPU** | Percentage of samples where the thread was executing on a CPU core. |
| **GC** | Percentage of samples where garbage collection was active. |
| **Exception** | Percentage of samples where an active exception was present. |

These give you an instant overview of what the process was doing. A
program with 95% GIL and 30% CPU is spending most of its time in Python
bytecode but is only on-CPU a third of the time; the rest is I/O
wait. A program with 5% GC suggests allocation pressure.

### The flamegraph tab

Click the **Flamegraph** tab to switch from the line-level heatmap to
an interactive flamegraph of the same data. The flamegraph shows nested
rectangles representing the call stack, with width proportional to time:

- **Hover** over a rectangle to see the function name, file, line, and
  sample count.
- **Click** to zoom into that subtree.
- **Ctrl+F** (or Cmd+F) to search for a function by name.
- Click the **root** to zoom back out.

The heatmap and flamegraph are two views of the same profile data. Use
the heatmap for line-level precision ("which line in *this* function is
slow?") and the flamegraph for call-tree overview ("what is the overall
shape of where time goes?").

### Bytecode and specialization views

When you profile with `--opcodes`, two additional views become available
in the toolbar:

- **Bytecode**: Expand individual lines to see opcode-level detail.
  Each Python source line compiles to several bytecode instructions; this
  view shows which specific instructions are hot. Useful when you suspect
  the cost is in attribute lookups vs. function calls vs. arithmetic on
  a single line.

- **Specialization**: Highlights whether bytecodes are running
  specialized (adaptive) or generic paths. CPython's specializing
  interpreter optimizes frequently-executed bytecodes. Lines shown in
  green are running specialized fast paths; lines in yellow are falling
  back to generic execution. This can reveal why seemingly simple code
  is slower than expected.

```python
%%profile --opcodes
total = 0
for i in range(2_000_000):
    total += i * 0.5
```

With opcodes enabled, you can expand the `total += i * 0.5` line to
see exactly which bytecodes (`BINARY_OP`, `LOAD_FAST`, `STORE_FAST`)
are consuming time and whether they are specialized.


## Saving profiles for later analysis

By default, the binary profile file is deleted after the heatmap
renders. To keep it for later analysis, use the `--output` flag:

```python
%%profile --output my_analysis.bin --mode cpu
import numpy as np

data = np.random.standard_normal(10_000_000)
np.sort(data)
np.fft.rfft(data)
```

The heatmap still displays inline, but the binary file is also saved
to `my_analysis.bin` (relative to the notebook's working directory).

You can then load it in a later cell with the Python API:

```python
import chronon
from collections import Counter

profile = chronon.read_profile("my_analysis.bin")
total = profile.sample_count or 1
print(f"Samples:  {total}")

on_cpu = sum(1 for s in profile if s.on_cpu)
gil_held = sum(1 for s in profile if s.has_gil)
print(f"CPU: {on_cpu / total * 100:.0f}%")
print(f"GIL: {gil_held / total * 100:.0f}%")

line_times = Counter()
for sample in profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    line_times[(leaf.file, leaf.line)] += profile.sample_interval_us

for (file, line), time_us in line_times.most_common(5):
    print(f"  {file}:{line}: {time_us / 1000:.1f}ms self")
```

This workflow is powerful for comparing profiles across runs, building
custom reports, or sharing data with colleagues. See
[How-To Guides](how-to.md) for recipes like diffing two profiles or
exporting collapsed stacks for external tools.

!!! tip "Save before long experiments"

    If you're profiling code that takes minutes to run, always use
    `--output`. If the kernel crashes or you accidentally clear the
    output, you still have the binary file and can re-render or analyze
    it without re-running the experiment.


## Programmatic rendering helpers

For non-notebook contexts, Chronon provides rendering utilities:

```python
from chronon.visualization import render_heatmap_html, render_text_heatmap
```

- **`render_heatmap_html(...)`** builds the same notebook HTML heatmap
  from a `Profile` and a source file. Useful for embedding in web
  dashboards or HTML reports.
- **`render_text_heatmap(...)`** renders an ANSI-colored heatmap for
  terminal output. Useful for CI logs or terminal-based workflows.


## See also

- **[API Reference](reference.md)**; full signature and type
  definitions for `profile_process`, `read_profile`, `Profile`, and all
  other API surfaces.
- **[How-To Guides](how-to.md)**; programmatic recipes for
  common tasks: diffing profiles, exporting stacks, live monitoring.
- **[Tutorial](tutorial.md)**; hands-on walkthrough of profiling
  from Python scripts.
- **[Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)**; in-depth
  explanation of wall, CPU, GIL, exception, and blocking modes.
- **[Platform Permissions](../guide/how-to.md#how-to-set-up-platform-permissions)**;
  ptrace setup on Linux and macOS.
- **[Native Profiling](../guide/concepts.md#native-stack-unwinding)**; hybrid
  Python + C stacks, debug symbols, and debuginfod.

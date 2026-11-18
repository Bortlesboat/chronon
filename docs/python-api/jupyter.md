# Jupyter Integration

Chronon provides a `%%profile` cell magic for Jupyter notebooks and IPython.
It profiles cell code and displays a heatmap in the notebook.
Use it to capture code and inspect results in the same environment.

This page walks through everything you need to use the Jupyter
integration effectively, from first setup to advanced workflows.


## Setup and installation

Install Chronon with the `jupyter` optional dependency into the notebook
kernel's Python environment. The `%%profile` magic is then ready as soon as
you load the extension.

```python
%pip install "chronon-profiler[jupyter]"
```

For an unreleased checkout, use the
[source build instructions](https://github.com/hudson-trading/chronon#build-from-source).
The kernel's environment must also contain IPython for the cell magic.

!!! tip "Virtual environments"

    Install Chronon into the Python environment of the notebook kernel.
    The server can use a different environment.
    The extension runs inside the kernel process.

Load the extension in a notebook cell:

```python
%load_ext chronon
```

You only need to run this once per kernel session. If you restart the
kernel, run it again. That is it. You now have access to the
`%%profile` cell magic.

!!! note "Permissions"

    The `%%profile` magic captures the notebook kernel process.
    It needs the same process-access permissions as the CLI.
    For permission errors, see [Platform permissions](../guide/how-to.md#how-to-set-up-platform-permissions).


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

    A cell that completes in a few milliseconds can produce too few samples for a useful heatmap.
    Aim for at least 100 ms of execution.
    If the output reports zero samples, increase the iteration count or data size.


## Magic arguments

The `%%profile` magic accepts options on the first line, before your
code begins:

```python
%%profile --duration 15 --mode cpu
# your code here
```

| Argument | Short | Default | Description |
|----------|-------|---------|-------------|
| `--duration` | `-d` | until cell finishes | Maximum profiling duration in seconds. If omitted, profiling runs until the cell completes. |
| `--interval` | `-i` | `100` | Sample interval in microseconds. Lower values give finer resolution but higher overhead. |
| `--mode` | `-m` | `wall` | Sampling mode: `wall`, `cpu`, `gil`, or `exception`. |
| `--opcodes` | | off | Insert synthetic per-frame opcode markers into the profile for instruction-level analysis. |
| `--subinterpreters` | | off | Include all Python interpreters. By default, capture only the main interpreter. |
| `--output` | `-o` | | Save the binary profile to a file for later analysis. |

Arguments follow standard CLI conventions. You can combine short forms:

```python
%%profile -d 10 -m cpu -i 50
# fast, CPU-focused profiling with 50us intervals
```


## Understanding the heatmap output

The heatmap displays time estimates beside each source line.
Colors identify lines with more sampled time.

### Color scale

Each line is highlighted with a color that ranges from **gray** (cold,
negligible time) through **yellow** and **orange** to **red** (hot,
significant time). The color is relative to the hottest line in the
profile. A line that consumes 50% of total time will be bright red,
while a line with 0.1% will be barely tinted.

Use the colors to find expensive lines before you inspect their numeric values.
Start with the red lines.

### Percentage and time columns

To the left of each source line, you will see:

- **Percentage**: What fraction of total profiling time this line is
  responsible for (e.g., `42.3%`).
- **Time**: The absolute duration in appropriate units. Microseconds
  for fast lines, milliseconds or seconds for slow ones.
- **Bar**: A proportional horizontal bar that gives you a quick visual
  sense of relative cost before you inspect numbers.

Lines with zero samples show no annotation.

### Cumulative vs Self time

The toolbar at the top of the heatmap lets you toggle between two views:

=== "Cumulative (default)"

    Each line's time **includes** time spent in functions that line
    calls. A line that calls `np.sort(data)` will show the full time
    spent inside `np.sort` and its C implementation.

    Use cumulative view to answer: "which lines are responsible for the
    most wall-clock time across their callees?"

=== "Self"

    Each line's time **excludes** callees. Only samples with that line as the leaf contribute to self time. A `for` loop
    header can show zero self time if all work happens inside the
    loop body's function calls.

    Use self view to answer: "Which lines account for direct sampled time?"

Start with **cumulative** to find expensive call sites.
Then select **self** to distinguish work in the caller from work in its callees.

### Runtime stats bars

At the top of the heatmap, you will see a set of progress bars with
aggregated runtime statistics across all samples:

| Bar | Meaning |
|-----|---------|
| **GIL** | Percentage of samples where the thread held the global interpreter lock. |
| **CPU** | Percentage of samples with the CPU flag. |
| **GC** | Percentage of samples where garbage collection was active. |
| **Exception** | Percentage of samples where an active exception was present. |

The default `wall` mode does not collect CPU state, so its CPU bar remains zero.
With `--mode cpu`, the profile retains only on-CPU samples.
That filtered profile cannot show the fraction of elapsed time on CPU.
For that measurement, use a CLI `--mode all` capture and the
[Python analysis recipe](how-to.md#how-to-understand-whether-your-code-is-cpu-bound-or-io-bound).
The other bars describe the status flags in the retained samples.

### The flamegraph tab

Click the **Flamegraph** tab to switch from the line-level heatmap to
an interactive flamegraph of the same data. The flamegraph shows nested rectangles
that represent the call stack, with width proportional to time:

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
  Each Python source line compiles to several bytecode instructions. This
  view shows which specific instructions are hot. Useful when you suspect
  the cost is in attribute lookups vs. function calls vs. arithmetic on
  a single line.

- **Specialization**: Shows whether bytecodes use specialized (adaptive) or generic paths.
  CPython optimizes bytecodes that execute frequently.
  Green lines use specialized paths. Yellow lines use generic execution.
  This can explain why simple code is slower than expected.

```python
%%profile --opcodes
total = 0
for i in range(2_000_000):
    total += i * 0.5
```

With opcodes enabled, you can expand the `total += i * 0.5` line to
see exactly which bytecodes (`BINARY_OP`, `LOAD_FAST`, `STORE_FAST`)
consume time and whether they are specialized.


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

gil_held = sum(1 for s in profile if s.has_gil)
print(f"GIL: {gil_held / total * 100:.0f}%")

line_times = Counter()
interval_us = profile.sample_interval_us
assert interval_us is not None
for sample in profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    line_times[(leaf.file, leaf.line)] += interval_us

for (file, line), time_us in line_times.most_common(5):
    print(f"  {file}:{line}: {time_us / 1000:.1f}ms self")
```

Use saved profiles for comparisons, custom reports, or data exchange with colleagues.
See [How-To Guides](how-to.md) for profile comparisons and collapsed stack export.

!!! tip "Save before long experiments"

    For code that takes minutes to run, use `--output` to retain the binary file.
    A kernel crash or cleared cell output does not remove that file.
    Use it to recreate the view or analyze the data without another run.


## Programmatic rendering helpers

For use outside notebooks, Chronon provides these output utilities:

```python
from chronon.visualization import render_heatmap_html, render_text_heatmap
```

- **`render_heatmap_html(...)`** builds the same notebook HTML heatmap
  from a `Profile` and a source file. Use it in web dashboards or HTML reports.
- **`render_text_heatmap(...)`** renders an ANSI-colored heatmap for
  terminal output. Useful for CI logs or terminal-based workflows.


## See also

- **[API Reference](reference.md)**: Signatures and type definitions for the complete API.
- **[How-To Guides](how-to.md)**: programmatic recipes for
  common tasks: profile comparisons, stack export, and live monitoring.
- **[Tutorial](tutorial.md)**: hands-on walkthrough of profiling
  from Python scripts.
- **[Profiling Modes](../guide/concepts.md#profiling-modes-and-thread-state)**: in-depth
  explanation of wall, CPU, GIL, exception, and blocking modes.
- **[Platform Permissions](../guide/how-to.md#how-to-set-up-platform-permissions)**:
  ptrace setup on Linux and macOS.
- **[Native Profiling](../guide/concepts.md#native-stack-unwinding)**: hybrid
  Python + C stacks, debug symbols, and debuginfod.

# Hybrid Merging

When `--native` mode is active, Chronon has two independent views of each
thread at the same moment in time: the
[Python call stack](sampling-python.md) (read from CPython's
`_PyInterpreterFrame` linked list) and the
[native call stack](native-unwinding.md) (obtained by unwinding the
hardware stack). Each view
alone is incomplete. This page describes how Chronon merges them into a
single unified hybrid stack.

---

## How the two stacks relate

Each time native code enters CPython's evaluator, CPython puts an internal
entry frame in the `_PyInterpreterFrame` chain. The entry frame is stored in
the evaluator's C stack activation. It separates one group of Python calls
from the next, and its address lies inside the native activation responsible
for that group.

Consider a program where Python calls a C extension, which calls back into
Python:

```
Python: main() -> process() -> [C extension] -> compute()
```

Chronon walks the Python frame chain from the innermost call outwards. The
internal entry frames appear in the chain but are not emitted:

```
compute     (helper.py:5)
entry frame at 0x1800              <- skipped, address recorded
process     (app.py:25)            <- is_entry
main        (app.py:10)
entry frame at 0x3800              <- skipped, address recorded
```

The visible Python frames form two groups. `compute` is the first group;
`process` and `main` are the second. The first visible frame after an entry
frame has `is_entry = true`, which marks the start of the next group. The
innermost group starts at the first visible frame and needs no marker.

The native stack for the same thread might look like this, also from the
innermost frame outwards:

```
_PyEval_EvalFrameDefault            SP 0x1000
_PyEval_EvalFrameDefault.cold       SP 0x1000  (same activation)
my_c_extension                      SP 0x2000
_PyEval_EvalFrameDefault            SP 0x3000
Py_RunMain                           SP 0x4000
```

The entry frame at `0x1800` falls between stack pointers `0x1000` and
`0x2000`, so it belongs to the activation at `0x1000`. The entry frame at
`0x3800` falls between `0x3000` and `0x4000`, so it belongs to the activation
at `0x3000`.

The lookup works the same with stripped binaries, compiler suffixes such as
`.cold` and `.lto_priv.N`, and the function names used by the 3.14 tail-call
interpreter.

---

## The merging algorithm

Chronon builds the mapping from the Python frame chain and native stack
pointers.

### Collect Python groups and entry-frame addresses

The Python walker splits visible frames at each `is_entry` boundary and keeps
the address of the internal entry frame for each group. The groups and
addresses are ordered from the innermost call to the outermost call.

The merger drops Chronon's synthetic `<native>` and `<GC>` markers before
counting groups.

### Plan the merge on raw native frames

Native unwinding produces a stack pointer for each physical activation.
Chronon maps the entry-frame addresses while the native stack is still raw.
Mapped activations are removed before symbolization. Unmatched CPython runtime
activations are also removed here unless `--show-python-runtime` is set.

For each mapped activation, Chronon records where its Python group belongs
among the remaining raw native frames. This list has one boundary per mapped
Python group. It does not copy stack pointers into the processed stack.

### Validate the mapping

The number of Python groups must equal the number of recorded entry frames.
The planner then walks both stacks in order and finds the native stack-pointer
interval containing each entry-frame address:

```
activation_sp <= entry_frame_address < caller_sp
```

Stack pointers must advance towards callers. Zero values are skipped, and
repeated values remain part of the same activation. If the native stack is
complete, every entry-frame address must fit in one of its intervals.

The captured registers and platform unwind information supply these stack
pointers. Frame pointers are optional.

### Substitute

Only the raw frame that owns the mapped interval is removed. If several raw
frames have the same stack pointer, the last one owns the interval up to the
caller's stack pointer. Earlier frameless activations remain in the stack.

Chronon then symbolizes the remaining native frames in one batch and writes
them straight into the hybrid stack. Python groups are inserted before the raw
frame at their recorded boundary. Inline frames keep the same raw-frame index,
so a group is inserted once before the whole inline expansion:

```
compute     (helper.py:5)
my_c_extension
process     (app.py:25)
main        (app.py:10)
Py_RunMain
```

Symbols supply native function names, source locations, and inline frames.
Entry addresses and stack pointers control alignment.

The output is a sequence of `HybridFrame` values, each tagged as either
Python or native:

```
HybridFrame::Python(FrameInfo)    --Python frame with function name, file, line
HybridFrame::Native(NativeFrame)  --native frame with optional symbol name
```

### Truncated native stacks

The native walk can stop at the frame limit or at an activation it cannot
unwind. Chronon keeps a captured prefix when all entry frames within it map
correctly, then emits `<truncated tail>` and the remaining Python groups.
Chronon records `NativeStackMaxFrames` or the framehop error as the failure
cause.

!!! warning "When merging fails"
    The merger rejects a complete native stack if the Python groups and entry
    frames disagree or an entry-frame address falls outside the captured stack.
    In non-blocking mode, this usually means the Python and native walks saw
    different states while the target kept running. Bad or incomplete unwind
    information can also make an entry frame impossible to map.

    The merger can fail in three ways:

    - `TooManyPythonGroups`: more Python groups than entry-frame addresses.
    - `TooFewPythonGroups`: fewer Python groups than entry-frame addresses.
    - `UnmappedEntryFrame`: an entry-frame address does not fit in any native
      stack-pointer interval.
    Live and deferred sampling reject a sample that cannot be aligned. Core
    file unwinding keeps the Python-only stack because the process can no
    longer be sampled again.

    Chronon tracks merge failures separately from native unwind failures and
    prints both breakdowns at the end of a run when `--show-stats` is set.

---

## See also

- [Sampling Python](sampling-python.md)
- [Native Stack Unwinding](native-unwinding.md)
- [Modules and Symbols](modules-and-symbols.md)
- [Blocking vs Non-blocking](blocking-mode.md)

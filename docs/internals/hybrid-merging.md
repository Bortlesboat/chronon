# Hybrid Merging

When `--native` mode is active, Chronon has two independent views of each
thread at the same moment in time: the
[Python call stack](sampling-python.md) (read from CPython's
`_PyInterpreterFrame` linked list) and the
[native call stack](native-unwinding.md) (obtained by unwinding the
hardware stack and [resolving symbols](modules-and-symbols.md)). Each view
alone is incomplete. This page describes how Chronon merges them into a
single unified hybrid stack.

---

## How the two stacks relate

The central insight is that every Python function call ultimately executes
inside CPython's bytecode evaluation loop, a C function called
`_PyEval_EvalFrameDefault`. This function appears in the native stack once
for each "batch" of Python frames. Between batches, there may be C
extension calls or other native code.

Consider a program where Python calls a C extension, which calls back into
Python:

```
Python: main() → process() → [C extension] → compute()
```

The native stack for this thread might look like:

```
_start                              ← process entry point
main                                ← C main()
Py_RunMain
PyRun_SimpleFileExObject
_PyEval_EvalFrameDefault            ← evaluating main() and process()
call_function
cfunction_call
my_c_extension                      ← the C extension code
PyObject_Call
_PyEval_EvalFrameDefault            ← evaluating compute()
_PyEval_EvalFrameDefault.cold       ← still in the eval loop
```

And the Python stack for the same moment:

```
main        (app.py:10)     ← is_entry (first eval group)
process     (app.py:25)
compute     (helper.py:5)   ← is_entry (second eval group)
```

Each Python frame carries an **`is_entry`** flag that Chronon sets during
the Python frame walk. This flag is `true` when the frame represents a
**C-to-Python transition**, the point where native code called back
into the Python interpreter. Chronon determines this by examining the
frame chain: when a frame's caller is not another Python frame (i.e. the
previous frame in the chain was entered from C code), the frame is marked
as an entry point.

The `is_entry` boundary marks where a C-to-Python transition happened.
`main` and `process` are in one group (entered from the first eval frame),
and `compute` is in another group (entered from the second eval frame).

---

## The merging algorithm

The merger performs the following steps:

**1. Identify eval frames in the native stack.**

Walk the native stack and find frames whose symbol name matches one of
CPython's eval loop functions. Chronon recognizes:

| Pattern | CPython Version |
|---------|-----------------|
| `_PyEval_EvalFrameDefault` | All supported versions |
| `PyEval_EvalFrameDefault` | Builds where the leading underscore is stripped from the symbol |
| `PyEval_EvalFrameEx` | Older CPython builds |
| `_TAIL_CALL_*.llvm.*` / `TAIL_CALL_*.llvm.*` | 3.14+ (tail-call interpreter, with or without leading underscore) |

Matching uses **substring search** (`contains`), not exact string
comparison. This is important because modern compilers create multiple
specialized copies of functions for various optimization purposes, and
each copy gets a suffix appended to the original name:

- `.cold`: a "cold path" split, where the compiler moves rarely-executed
  code into a separate copy to improve instruction cache locality
- `.lto_priv.N`: a private copy created during Link-Time Optimization
- `.isra.N`: Interprocedural Scalar Replacement of Aggregates, where the
  compiler replaces struct parameters with individual scalars
- `.constprop.N`: a specialized copy where some parameters have been
  replaced with known constant values
- `.part.N`: a piece of a function that was split into multiple parts

All of these are still semantically `_PyEval_EvalFrameDefault` and must be
recognized as eval frames for the hybrid merge to work correctly.

**2. Group the Python frames.**

Walk the Python stack and split it into groups at each `is_entry` boundary.
Each group corresponds to one C-to-Python transition, one eval frame in
the native stack. During this step, **synthetic frames** are filtered out:
frames named `<native>` and `<GC>` are special markers that Chronon's
Python frame walker inserts to indicate transitions to native code or
garbage collection. These markers are not real Python function calls and
must not affect the group count, or the alignment check in the next step
would fail.

If the first visible Python frame is an entry boundary and the native stack
contains an extra eval frame, the merger leaves that eval slot empty. This can
happen when the Python walk skips a dying frame during return.

**3. Validate alignment.**

The number of Python frame groups must equal the number of eval frames. If
they don't match, the merge cannot proceed safely, with two exceptions. CPython
can enter eval before linking its interpreter frame; one extra adjacent leaf
eval frame in a complete native stack is therefore safe to omit. This entry case
and the skipped-dying-frame return case are mutually exclusive. The other is when
the native walk stopped early (a framehop error or the frame limit) before
reaching *any* eval frame, every Python frame is known to live outward of
the captured native prefix. Numba and some native extensions trigger this
by stopping the unwinder inside JIT-compiled code. In that case Chronon
emits the native prefix, a synthetic `<truncated tail>` marker, and then
the Python frames. Unlike `<native>` and `<GC>`, this marker survives into
the output, so it also shows up in Python-only views of the stack, flagging
where the native information ends.

**4. Substitute.**

Replace each eval frame in the native stack with the corresponding group
of Python frames. The result interleaves Python and native frames in their
true execution order:

```
_start
main
Py_RunMain
PyRun_SimpleFileExObject
main        (app.py:10)             ← Python frames replace first eval frame
process     (app.py:25)
call_function
cfunction_call
my_c_extension                      ← native C extension code
PyObject_Call
compute     (helper.py:5)           ← Python frame replaces second eval frame
```

The output is a sequence of `HybridFrame` values, each tagged as either
Python or native:

```
HybridFrame::Python(FrameInfo)    --Python frame with function name, file, line
HybridFrame::Native(NativeFrame)  --native frame with optional symbol name
```

!!! warning "When merging fails"
    If the number of Python frame groups doesn't match the number of eval
    frames, the merger cannot produce a correct hybrid stack. This can
    happen for several reasons:

    - **Torn stack.** In non-blocking mode, the Python stack was read at a
      slightly different moment than the native stack, and they are
      inconsistent with each other.
    - **Unusual C-to-Python transitions.** A C extension calls back into
      Python without going through the standard eval loop.
    - **Interpreter internals.** Certain interpreter states (finalization,
      garbage collection) can create transient misalignments.

    Each merge failure is classified by a concrete cause so that the
    error breakdown surfaces the actual reason rather than collapsing
    everything into a generic "merge failed":

    - **`TooManyPythonFrames`** / **`TooFewPythonFrames`**: The number
      of Python frame groups disagrees with the number of eval frames
      seen on the native stack. The error includes both counts so the
      asymmetry is visible at a glance.
    - **`NativeStackTruncation`**: The native unwind hit the captured
      stack-memory limit before reaching all eval frames, leaving the
      merger with a truncated input.
    - **`NativeFramehopDidNotAdvance`**: The native unwinder produced
      the same frame twice in a row, so framehop refused to keep
      walking. Usually a missing or wrong unwind descriptor.
    - **`NativeFramehopReturnAddressNull`**: Framehop hit a null return
      address before reaching all eval frames.
    - **`NativeFramehopMovedBackwards`**: Framehop returned a stack
      pointer below the previous frame; another sign of bad unwind
      info.
    - **`NativeFramehopIntegerOverflow`**: Address arithmetic overflowed
      while preparing the next frame.
    - **`NativeStackPreparationFailed`**: The captured stack snapshot
      could not be turned into a framehop input at all (typically a
      register-state or memory-read failure further down).

    On merge failure, Chronon falls back to showing only the Python frames,
    filtered to remove synthetic markers like `<native>` and `<GC>`. The
    truncated-tail case described in step 3 is not a merge failure: it
    produces a hybrid stack and is counted under the truncation that caused
    it (a framehop error, or the frame limit as
    `NativeStackMaxFrames`) rather than as a merge error.

    Chronon tracks counts and percentages for each of these causes
    (along with non-merge native errors like register capture failures,
    stack read failures, and frame-limit truncations) and prints the
    breakdown at end of run when `--show-stats` is set. This helps
    distinguish "incomplete unwind info" from "torn stack" from "unusual
    interpreter state."

---

## See also

- [Sampling Python](sampling-python.md)
- [Native Stack Unwinding](native-unwinding.md)
- [Modules and Symbols](modules-and-symbols.md)
- [Blocking vs Non-blocking](blocking-mode.md)

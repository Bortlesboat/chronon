# Hybrid merging

With `--native`, Chronon reads two stacks for each sampled thread. The Python
walk follows CPython's `_PyInterpreterFrame` chain. The native walk starts from
the thread's registers and unwinds the machine stack. Neither stack contains
enough information on its own, so Chronon merges them before it records the
sample.

In blocking mode both walks happen while the thread is stopped. In nonblocking
mode the process can move between the two reads. A merge can therefore fail if
the Python call chain changes at the wrong time; Chronon rejects that thread's
sample instead of joining stacks that do not agree.

## Finding the Python groups

When native code enters CPython's evaluator, CPython adds an internal entry
frame to the `_PyInterpreterFrame` chain. It is not a Python call and Chronon
does not show it in the profile. Its address is useful, though: the frame lives
inside the native evaluator activation that owns the adjacent group of Python
calls.

For example, Python may call an extension which then calls back into Python:

```
main -> process -> [C extension] -> compute
```

The Python walk, from the innermost frame out, looks roughly like this:

```
compute                 group entry address: 0x1800
[interpreter frame at 0x1800, skipped]
process                 group entry address: 0x3800
main
[interpreter frame at 0x3800, skipped]
```

Chronon initially marks the first real frame in a group as pending. When the
walker reaches the skipped interpreter frame, it writes that address onto the
group's first `FrameInfo`. The address and the group cannot get out of step
because they are stored together. The frame cache preserves the same field on
full and partial hits.

Synthetic import markers are not groups. They stay next to the Python group
that follows them. The merger discards `<GC>` placeholders.

## Matching groups to native activations

The native walk records a stack pointer for each raw native frame. A matching
stack might be:

```
_PyEval_EvalFrameDefault       SP 0x1000
_PyEval_EvalFrameDefault.cold  SP 0x1000
my_c_extension                 SP 0x2000
_PyEval_EvalFrameDefault       SP 0x3000
Py_RunMain                     SP 0x4000
```

An entry address belongs to the half-open stack interval containing it:

```
activation_sp <= entry_address < caller_sp
```

Here `0x1800` maps to the activation at `0x1000`, and `0x3800` maps to the one
at `0x3000`. Equal stack pointers are part of one physical activation, so the
last raw frame with that pointer owns the interval. Zero stack pointers are
ignored. A decrease in stack pointers makes the mapping invalid.

This uses the stack pointers produced by the platform unwinder. Frame pointers
are not required; DWARF or compact unwind information works too.

The mapping happens before symbolization. Chronon removes each matched
evaluator activation and, unless `--show-python-runtime` is set, unmatched
CPython runtime frames. It records an insertion boundary for each Python group
and symbolizes only the native frames that remain. Compiler suffixes, inline
frames, and changes to CPython's evaluator symbol names cannot affect the
alignment because symbols are not consulted.

For the example above, the result is:

```
compute
my_c_extension
process
main
Py_RunMain
```

Inline expansion does not duplicate a Python group. Every symbolized inline
frame keeps the index of its raw input frame, and the group is inserted once at
that input boundary.

## Truncation and failed merges

If the native unwinder stops early, Chronon keeps the prefix whose entry
addresses mapped successfully. It adds `<truncated tail>` before the Python
groups that lie beyond the captured native stack. The native unwind reason is
reported separately.

A complete native stack is rejected when a Python group has no completed entry
address (`MissingEntryFrame`) or an address does not fit any native stack
interval (`UnmappedEntryFrame`). Live and deferred sampling drop that thread's
sample. Core-file unwinding keeps the Python-only stack because there is no
later sample to retry.

Merge failures appear in `--show-stats` separately from native unwind failures.

## See also

- [Sampling Python](sampling-python.md)
- [Native stack unwinding](native-unwinding.md)
- [Modules and symbols](modules-and-symbols.md)
- [Blocking vs nonblocking](blocking-mode.md)

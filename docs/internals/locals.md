# Local Variable Inspection

When you run `chronon dump --locals`, the profiler shows not just which
functions are on the stack but what their variables contain at the
moment of capture. This works on live processes and core dumps alike,
and the profiler never executes code in the target: it reads raw
`PyObject*` pointers from remote memory and renders them into readable
text.

That last part is where the complexity lives. A raw pointer might lead
to a simple integer, or to a dict containing lists of dicts containing
circular references to themselves. The pointer might point to freed
memory, or to a container with ten million items. The renderer must
produce useful output in every case, within bounded time and bounded
space, without crashing. This page explains how.

For the user-facing command and usage, see
[How-To: Inspect local variables](../guide/how-to.md#how-to-inspect-local-variables).

---

## Where locals come from

A CPython `_PyInterpreterFrame` holds two structures that together
describe a frame's local variables:

**`localsplusnames`** on the code object is a tuple of Python string
objects, one per local slot. The first `co_argcount` entries are the
function's arguments; the rest are local variables. This tuple is
shared by all frames executing the same function, since variable names
don't change between invocations.

**`localsplus`** on the frame itself is a flat array of `PyObject*`
pointers, one per slot. This is the actual state: slot 0 holds the
first argument's value, slot 1 the second, and so on. A null pointer
means the variable is unbound (not yet assigned, or deleted with `del`).

```
Code object                          Frame
┌───────────────────┐               ┌───────────────────┐
│ co_argcount = 2   │               │ localsplus        │
│ localsplusnames ──┼───┐           │ ┌─────────────┐   │
└───────────────────┘   │           │ │ slot 0 ─────┼───┼──→ PyObject (arg "self")
                        ▼           │ │ slot 1 ─────┼───┼──→ PyObject (arg "data")
                  ┌───────────┐     │ │ slot 2 ─────┼───┼──→ PyObject (local "result")
                  │ tuple     │     │ │ slot 3      │   │    (NULL — unbound)
                  │ "self"    │     │ └─────────────┘   │
                  │ "data"    │     └───────────────────┘
                  │ "result"  │
                  │ "temp"    │
                  └───────────┘
```

The profiler reads the names tuple first. It reads the tuple header to
get `ob_size` (the slot count, capped at 1024 to bound memory reads),
then iterates the item pointers, reading each as a Python string. If a
name pointer is null or unreadable, the slot gets a synthetic name like
`local_0`.

Then it reads the `localsplus` array in a single bulk read: `count ×
pointer_size` bytes starting from the frame's `localsplus` offset. Each
pointer is masked to clear CPython 3.12+'s low tag bits
(`PY_TAG_BITS = 2`). Null pointers after clearing are unbound slots and
are skipped in the output.

At this point the profiler has a list of `(name, pointer, is_argument)`
triples. The hard part is turning each pointer into readable text.

---

## Why rendering is hard

A naive approach would be: follow the pointer, read the object, render
it as a string. If it's a container, recurse into its children. This
works fine for `x = 42` but falls apart quickly:

- A `dict` with 50,000 entries would produce megabytes of output that
  scrolls the interesting frames off-screen.
- A circular reference (`a = []; a.append(a)`) would loop forever.
- A stale pointer into freed memory would crash or produce garbage.
- A deeply nested structure could exhaust any recursive budget before
  reaching sibling variables, starving them of output.

The solution is a **two-phase pipeline**: first build a bounded plan of
the object graph, then format the plan into text. The separation is
deliberate. A single recursive pass that walks pointers and builds
strings simultaneously has predictable failure modes: one deep branch
eats the entire character budget before siblings get any, mid-render
memory failures leave half-assembled strings, and cycle detection
interleaved with string assembly is fragile. Splitting the phases
eliminates all of these.

!!! info "Per-binding isolation"
    Each local variable gets its own fresh renderer with independent
    quota state. One enormous variable cannot degrade the rendering of
    its neighbors. If `data` is a 100,000-element list and `config` is a
    small dict, both get the same opportunity to produce useful output.

---

## Phase 1: Planning the object graph

The planner starts from a root pointer and builds a bounded in-memory
graph of the objects reachable from it. It uses **breadth-first
traversal** rather than depth-first, because BFS preserves top-level
structure under tight budgets. If you have a dict with ten keys and each
key maps to a nested structure, BFS shows you all ten keys (with
truncated values) rather than fully expanding the first key and showing
nothing else.

### Quotas

Every step of the walk is gated by quotas that prevent runaway
expansion. Before the planner issues any new remote memory read, it
checks whether the relevant quota has been exhausted. If it has, the
current subtree is marked as truncated and the planner moves on.

| Quota | Range | Purpose |
|-------|-------|---------|
| Nodes | 128–16,384 | Total objects the planner will visit |
| Edges | 256–32,768 | Total parent→child relationships |
| Depth | 3 | Maximum nesting levels to expand |
| Children per container | 16 | Maximum items read from a single list, dict, set, or tuple |
| Characters | 256 | Budget for the final rendered string |

The node and edge limits are computed from the other parameters as
`breadth² × depth`, then clamped to the ranges above. This formula
gives enough room for coherent subtrees (a 16-element dict where each
value is itself a small list) while bounding worst-case reads for
pathological inputs.

### How nodes and edges work

Each node in the planned graph represents one Python object, keyed by
its remote address. This means shared references are detected
automatically: if two list elements point to the same object, the
planner creates one node and two edges pointing to it, rather than
expanding the object twice. Cycles are a special case of shared
references: the planner sees that the address is already in the graph
and reuses the existing node.

Edges come in two shapes. **Single-child edges** represent list
elements, tuple elements, and set members: the edge points to one child
node. **Pair-child edges** represent dict entries: the edge points to a
key node and a value node. This mirrors the semantic structure of Python
containers.

When the planner creates a node, it reads just enough of the remote
object to produce a **summary**: a coarse type tag (int, str, list,
dict, etc.), the Python `tp_name`, an estimated child count (e.g.
`ob_size` for tuples), and a container style (what brackets and
separators to use when formatting). This summary costs one or two
remote reads per object and is enough for the planner to decide whether
to expand children.

### Frontier selection

When multiple container nodes are waiting to be expanded at the same
depth level, the planner scores them by **salience** to decide which to
expand first. Containers score higher than scalars. Small containers
(1–32 items) are preferred over empty ones or very large ones (>256
items). Deeper nodes score lower. The effect is that the planner
prioritizes expanding small, information-dense containers — the ones
most likely to produce useful triage output under a tight budget.

### The walk

The algorithm is:

1. Insert the root as a node. Read its summary. If it's a container,
   enqueue it in the frontier at depth 0.

2. Pop the highest-salience node from the current depth level.

3. Open a type-specific **cursor** for its children (lists, dicts,
   tuples, and sets each have their own cursor logic). Iterate the
   cursor, inserting each child as a new node and recording edges.
   Stop when the per-container fanout limit is hit, a global quota is
   exhausted, or the cursor has no more items.

4. Enqueue any newly discovered container children at depth + 1.

5. Repeat until the frontier is empty or all quotas are spent.

The result is a planned graph: a map of nodes and edges with truncation
flags on any node where the planner stopped early.

---

## Phase 2: Formatting

The formatter takes the planned graph and produces a Python-like string.
Because all structural decisions were made during planning, there are no
further surprises: no remote memory reads for structure (only for
scalar values like string content), no unexpected expansions, and
deterministic output for the same input graph.

### Character budgeting

The formatter enforces a hard character limit (default 256) on the
final string. Budget flows from the outermost container inward. First,
characters are reserved for brackets and separators. The remaining
budget is divided among child edges. Each child is rendered recursively
with its allocated share. If a child would get fewer than 6 characters
(the minimum for anything useful), or fewer than 8 for a container
child, the formatter stops emitting children and appends `...` to
signal truncation.

If the assembled string somehow exceeds the budget after rendering
(rounding in nested allocations), it is hard-capped and terminated
with `...`.

### Cycles and errors

The formatter tracks the set of nodes currently on the rendering path.
If it encounters a node that is already active (a cycle), it emits
`<recursion>` instead of recursing. When a scalar value can't be read
from remote memory, the formatter emits `<?>`. These markers are stable
and deterministic: the same graph always produces the same output.

### Container styles

Each container type defines its own formatting conventions, chosen to
match how Python developers expect to see these values:

| Type | Open/close | Singleton | Example |
|------|-----------|-----------|---------|
| `list` | `[ ]` | `[42]` | `[1, 2, 3]` |
| `tuple` | `( )` | `(42,)` | `(1, 2, 3)` |
| `dict` | `{ }` | `{"a": 1}` | `{"a": 1, "b": 2}` |
| `set` | `{ }` | `{42}` | `{1, 2, 3}` |
| `frozenset` | `frozenset({ })` | `frozenset({42})` | `frozenset({1, 2})` |

Single-element tuples get a trailing comma (`(42,)`) to match Python
syntax. The trailing comma is suppressed when the tuple is truncated,
because the `...` already signals that there is more content.

!!! tip "Reading truncated output"
    When you see `[1, 2, ...]` in the output, it means the list has more
    elements but the renderer stopped at its per-container limit (16 items
    by default) or ran out of character budget. The actual list is intact
    in the target; only the *display* is truncated. The same applies to
    nested containers: `{"a": {...}, "b": [...]}` means the inner
    structures exist but were not expanded because the depth limit was
    reached.

---

## Type classification

Before the planner can decide how to handle an object, it needs to know
its type. Classification happens for every node in the graph, so it must
be fast. The classifier uses a two-tier strategy to minimize remote
memory reads.

### Fast path: subclass flag bits

CPython stores type identity flags in the type object's `tp_flags`
field. The profiler reads the object header to find `ob_type`, reads
the type object to find `tp_flags`, and checks the subclass bits. Five
of the six common container and scalar types can be identified this way:

| Flag | Type | Extra read needed? |
|------|------|--------------------|
| `LIST_SUBCLASS` (bit 25) | `list` | No |
| `TUPLE_SUBCLASS` (bit 26) | `tuple` | No |
| `BYTES_SUBCLASS` (bit 27) | `bytes` | No |
| `UNICODE_SUBCLASS` (bit 28) | `str` | No |
| `DICT_SUBCLASS` (bit 29) | `dict` | No |

When a flag matches, the classifier returns immediately without reading
the type name string. This saves one remote memory read per object,
which adds up across hundreds of nodes in a planned graph.

### Slow path: reading `tp_name`

Some types share a flag bit or have no flag at all. In these cases the
classifier reads the `tp_name` C string (up to 96 bytes) from the type
object:

- **`bool`** sets `LONG_SUBCLASS` (booleans are ints in CPython), so
  the classifier must read `tp_name` to distinguish `"bool"` from
  `"int"`.
- **`float`**, **`NoneType`**, **`set`**, and **`frozenset`** have no
  subclass flag and always require a name read.
- **Unknown types** (user-defined classes, C extension types) are read
  for display: they render as `<typename at 0x...>` with no further
  pointer-chasing.

---

## Type-specific value reading

Once the planner has classified an object and the formatter needs its
textual representation, a type-specific reader extracts the actual value
from remote memory. Each reader understands the corresponding CPython
internal layout.

### Integers and booleans

CPython represents integers using an arbitrary-precision format:
`lv_tag` encodes the sign and digit count, and `ob_digit[]` is an array
of 30-bit limbs (base 2³⁰). The reader reconstructs the decimal value
by combining the limbs.

```
PyLongObject
┌──────────────────────┐
│ ob_type ──→ int      │
│ lv_tag   (sign+size) │
│ ob_digit[0]  ────────┼── 30-bit limb (least significant)
│ ob_digit[1]  ────────┼── 30-bit limb
│ ...                  │
└──────────────────────┘
```

Booleans are a subclass of `int` in CPython, so they use the same
storage; the reader normalizes the numeric value to `True` or `False`.

### Floats

A single 8-byte `ob_fval` field (IEEE-754 binary64) at a known offset.
The reader interprets it directly and formats with standard decimal
notation.

```
PyFloatObject
┌──────────────────────┐
│ ob_type ──→ float    │
│ ob_fval   (8 bytes)  │──→ IEEE-754 double → "3.14159"
└──────────────────────┘
```

### Strings

CPython stores strings in several internal representations depending on
content. The reader checks the **unicode state** flags to determine
three things: whether the string data is stored inline in the object
(compact) or via a pointer (non-compact), and what the per-character
element width is (1 byte for ASCII/Latin-1, 2 bytes for UCS-2, 4 bytes
for UCS-4).

```
Compact string (most common)       Non-compact string
┌────────────────────────┐         ┌────────────────────────┐
│ ob_type ──→ str        │         │ ob_type ──→ str        │
│ length                 │         │ length                 │
│ hash                   │         │ hash                   │
│ state: compact=1       │         │ state: compact=0       │
│   kind: 1 (Latin-1)    │         │   kind: 2 (UCS-2)      │
│ ┌──────────────────┐   │         │ data ──→ external buf  │
│ │ inline data ...  │   │         └────────────────────────┘
│ └──────────────────┘   │
└────────────────────────┘
```

The reader reads the appropriate number of bytes, capped by the
character budget, decodes to UTF-8, and applies escaping for special
characters (`\n`, `\r`, `\t`, `\\`, `\"`). The result is double-quoted.

### Bytes

The `ob_sval` payload is stored inline in the object. The reader reads
`ob_size` bytes (capped by the character budget) and formats as a Python
bytes literal: printable ASCII bytes are emitted directly, non-printable
bytes become hex escapes (`\xHH`), and the result is prefixed with `b"`.

```
PyBytesObject
┌──────────────────────┐
│ ob_type ──→ bytes    │
│ ob_size              │
│ ob_shash             │
│ ┌──────────────────┐ │
│ │ ob_sval[] inline │ │──→ b"\x89PNG\r\n..."
│ └──────────────────┘ │
└──────────────────────┘
```

### Lists

A list stores its element count in `ob_size` and a pointer to an
external array of `PyObject*` pointers in `ob_item`. The cursor reads
pointers from this out-of-line array one at a time. Each becomes a
child node in the planned graph.

```
PyListObject                       External array
┌──────────────────────┐          ┌───────────────────┐
│ ob_type ──→ list     │          │ ptr ──→ PyObject  │  item 0
│ ob_size = 3          │          │ ptr ──→ PyObject  │  item 1
│ ob_item ─────────────┼────────→ │ ptr ──→ PyObject  │  item 2
│ allocated = 4        │          │ (unused)          │
└──────────────────────┘          └───────────────────┘
```

### Tuples

Similar to lists, but element pointers are stored **inline** in the
object body starting at `ob_item`, not via an external pointer. The
cursor reads from a contiguous region of the object itself, which is
slightly cheaper (no extra pointer dereference).

```
PyTupleObject
┌──────────────────────┐
│ ob_type ──→ tuple    │
│ ob_size = 3          │
│ ob_item[0] ──→ PyObj │  (inline)
│ ob_item[1] ──→ PyObj │  (inline)
│ ob_item[2] ──→ PyObj │  (inline)
└──────────────────────┘
```

### Dicts

Dicts are the most complex type because CPython uses two storage modes
and three entry layouts.

The dict object has two key fields: `ma_keys` (a pointer to the keys
structure) and `ma_values` (a pointer to a separate values array, or
null). When `ma_values` is null, the dict is in **combined mode**: both
keys and values live in an entries array inside the keys structure.
When `ma_values` is non-null, the dict is in **split mode**: the keys
structure holds only keys, and values are stored in a separate array.

```
Combined mode                        Split mode

PyDictObject                         PyDictObject
├── ma_keys ──→ PyDictKeysObject     ├── ma_keys ──→ PyDictKeysObject
│               ├── dk_kind          │               ├── dk_kind = 2
│               ├── dk_nentries      │               ├── dk_nentries
│               ├── dk_indices[...]  │               ├── dk_indices[...]
│               └── entries[]        │               └── entries[]
│                   ├── key, value   │                   └── key only
│                   ├── key, value   │
│                   └── ...          └── ma_values ──→ [val₀, val₁, ...]
└── ma_values = NULL
```

The `dk_kind` field in the keys structure determines the entry layout.
**General entries** (kind 0) include a hash, key pointer, and value
pointer (24 bytes on 64-bit). **Unicode entries** (kind 1) omit the
hash and store key and value pointers only (16 bytes). **Split entries**
(kind 2) store only key pointers; values come from `ma_values`.

The entries array starts after a hash index table whose size is
determined by `dk_log2_index_bytes`. The cursor computes the entries
base address, then iterates `dk_nentries` slots. Null keys are empty
slots. In combined mode, null values are tombstones (deleted entries
where a dummy key is kept to preserve hash-probing chains). In split
mode, null values in the external array are deleted entries. Both are
skipped.

!!! note "Debug offset fallbacks"
    When the debug offsets for `ma_keys` and `ma_values` are not
    available (some older builds omit dict-specific offsets), the cursor
    falls back to a hardcoded compatible layout based on CPython's
    `PyDictObject` struct definition. This means locals inspection works
    even on builds that don't fully populate the debug offsets table.

### Sets

Sets use an open-addressed hash table. The `table` pointer references
an array of `(key, hash)` entries, and `mask` gives the table size
minus one. The cursor scans all `mask + 1` slots — not just the `used`
count — because the hash table may contain tombstones (entries with
`hash == -1`) and empty slots interleaved with live entries. Null keys
and tombstones are skipped.

```
PySetObject                        Hash table (mask+1 slots)
┌──────────────────────┐          ┌────────────────────────┐
│ ob_type ──→ set      │          │ key ──→ PyObj, hash    │  slot 0
│ used = 3             │          │ (NULL)                 │  slot 1 (empty)
│ mask = 7             │          │ key ──→ PyObj, hash    │  slot 2
│ table ───────────────┼────────→ │ (NULL, hash=-1)        │  slot 3 (tombstone)
│ ...                  │          │ key ──→ PyObj, hash    │  slot 4
└──────────────────────┘          │ (NULL)                 │  slot 5 (empty)
                                  │ (NULL)                 │  slot 6 (empty)
                                  │ (NULL)                 │  slot 7 (empty)
                                  └────────────────────────┘
```

`frozenset` uses the identical layout and cursor; only the container
style changes (`frozenset({...})` vs `{...}`).

---

## User objects

Everything above renders the built-in container shapes that CPython
defines once. User classes render as `<MyConfig at 0x...>` under that
scheme, with none of the state the caller cares about. The
user-object cursor recovers `attr=value` pairs for arbitrary class
instances by reading from the same memory the interpreter consults
during attribute lookup, without invoking descriptors or
`__getattr__` hooks.

CPython has accumulated three mechanisms for attaching state to an
instance, and any given class can use one, two, or all three at once.
Two of them (managed dicts and inline values) moved between CPython
3.12 and 3.13. The locator collapses the variations into a single
`AttributeSource` enum before the cursor sees them.

### Where instance attributes live

```
                                    Three storage modes

obj_addr
   │
   ▼
┌─────────────────────────────┐
│ PyObject body               │  Inline values (3.13+, INLINE_VALUES flag)
│  ob_refcnt, ob_type, ...    │  live at obj_addr + tp_basicsize.
│  user fields                │  Paired with split keys cached on the
│                             │  type (heap_type.ht_cached_keys).
├─────────────────────────────┤◄── obj_addr + tp_basicsize
│ Inline PyDictValues         │
│  size, valid, values[]      │
└─────────────────────────────┘

obj_addr - sizeof(preheader)
   │                             Managed dict slot (MANAGED_DICT flag).
   ▼                             One pointer-sized slot just before the
┌─────────────────────────────┐  object body, addressed by stepping back
│ managed_dict slot           │  over the GIL or free-threaded preheader.
└──────┬──────────────────────┘
       │
       │   3.13+: holds a regular PyDict* (full dict mode)
       │
       │   3.12 PyDictOrValues: a tagged pointer where bit 0 set means
       │   "this is actually values - 1, add 1 back to recover the
       │   inline PyDictValues address."
       ▼

obj_addr + tp_dictoffset
   │                             Legacy explicit dict slot. Used by
   ▼                             classes without MANAGED_DICT. A positive
┌─────────────────────────────┐  tp_dictoffset is an absolute offset from
│ PyObject * (the dict)       │  the start of the object body.
└─────────────────────────────┘
```

`locate_attribute_source()` checks these in priority order:

1. **`Py_TPFLAGS_MANAGED_DICT`.** The pointer slot sits in a
   pre-header just before the object body. The size of that
   pre-header differs between GIL builds (three pointer-sized slots,
   with the first holding the dict-or-values pointer) and
   free-threaded builds (one slot); the locator picks the right
   distance from `offsets.free_threaded`. A null slot means no
   attributes have been set yet.

2. **3.12 split-tag fast path.** On 3.12 only, the managed slot
   doubles as a tagged pointer: if the low bit is set the pointer is
   really `(PyDictValues *) - 1`, and the values address is recovered
   by adding the tag back. This is the equivalent of CPython's
   internal `_PyDictOrValues_GetValues()`. Recognizing the tag avoids
   materializing a full dict for instances that never escaped
   split-key storage.

3. **3.13+ inline values.** When the type also carries
   `Py_TPFLAGS_INLINE_VALUES`, the values array lives directly after
   the object body at `obj_addr + tp_basicsize`. The locator confirms
   the array is initialized by reading the one-byte `valid` field in
   the `PyDictValues` header. The matching keys come from the type's
   cached split keys at `heap_type.ht_cached_keys`, whose offset
   depends on the build.

4. **Legacy `tp_dictoffset`.** For classes without `MANAGED_DICT`, a
   positive `tp_dictoffset` gives the absolute byte offset of the
   instance's `__dict__` pointer. Negative offsets (used for
   variable-size instances where the dict lives in the tail) are not
   followed; the tail size varies by class and recovering it from
   partially validated debug data is not worth the risk for a
   read-only renderer.

Whichever path produces a result is normalized to one of two shapes:
`AttributeSource::Dict(dict_addr)` drives a normal `DictCursor`, and
`AttributeSource::Split { keys_addr, values_addr }` drives a split
`DictCursor` that pairs the type's shared keys with the instance's
values array. Both feed into the same dict-cursor machinery
described in [Dicts](#dicts).

### `__slots__` and the MRO walk

`__slots__` is the second source of instance state, and it does not
live in a dict at all. A class with `__slots__` reserves dedicated
storage in the object body and exposes each slot through a
**member_descriptor** placed in the class's `__dict__`. Reading a
slot value means: find the descriptor, extract the offset and type
metadata it carries, then read the pointer at that offset inside the
instance.

```
type.__dict__                       Instance body
┌──────────────────────────────┐    ┌──────────────────────────────┐
│ "host" → member_descriptor ──┼───→│ ob_refcnt, ob_type, ...      │
│ "port" → member_descriptor   │    │ slot @ offset 16 ──→ PyObj   │ ← "host"
│ "_internal" → descriptor     │    │ slot @ offset 24 ──→ PyObj   │ ← "port"
└──────────────────────────────┘    │ ...                          │
        │                           └──────────────────────────────┘
        │
        ▼
member_descriptor                   member_def (PyMemberDef)
┌────────────────────────────┐      ┌────────────────────────────┐
│ d_member ──────────────────┼─────→│ name, type, offset, flags  │
└────────────────────────────┘      └────────────────────────────┘
```

`scan_slot_descriptors()` walks the instance's MRO from
`type_info.addr.tp_mro` (capped at 64 entries to bound a corrupt
target). For each class in the MRO it opens a `DictCursor` over that
class's `tp_dict` and scans up to `MAX_CLASS_DICT_SCAN` (512) entries,
keeping only the ones whose value is a **data descriptor**, that is,
a descriptor whose type defines `tp_descr_set`. Data descriptors win
over the instance dict in normal attribute lookup, so they are what
`obj.x` would actually resolve to.

Of the data descriptors, only the ones whose type name is
`member_descriptor` describe `__slots__` storage. For each, the cursor
reads the descriptor's `d_member` field to find the `PyMemberDef`,
then validates the `(type, flags, offset)` triple as an absolute
object slot (rejecting relative members, non-object types, and
negative offsets) before reading the pointer at
`obj_addr + member_offset`.

Two caches keep this cheap. Within one MRO walk, the
`DescriptorTypeCache` memoizes per-descriptor-type answers to "is
this a data descriptor?" and "is this a `member_descriptor`?" so the
expensive `tp_descr_set` and `tp_name` reads happen once per type
rather than once per slot. Across locals in the same frame, the
caller passes a per-frame `slot_attrs_cache` keyed on object address
so two locals that point at the same instance, or two instances of
the same class, do not pay the MRO walk twice.

Both walks are bounded: at most 64 slot attributes per instance, at
most 512 entries scanned per class dict, and the descriptor-candidate
scan stops once it has consumed the visible+candidate budget the
cursor was created with. If any limit fires, the result is marked
incomplete so the formatter can render the trailing `, ...` overflow
marker.

### Merging slots and dict entries

`ObjectAttrCursor` exposes the combined attribute set as a single
`ChildCursor`. It emits slot attributes first (matching the lookup
order: data descriptors take precedence over instance dicts), then
drives the dict cursor for whichever `AttributeSource` was located.
A `seen_labels` set deduplicates between the two, so a slot and a
dict entry that share a name do not both appear.

Attribute names are rendered to labels by `format_attr_name`. An
ASCII identifier (starts with `_` or a letter, continues with `_` /
letters / digits) renders bare: `host=...`. Anything else, including
non-ASCII names and entries whose key is not a string, renders
bracketed and quoted: `["weird key"]=...`. The bracketed form is
deliberately Python-ish; readability wins over strict
copy-and-evaluate round-tripping, since `--locals` is a triage view.

### Dunder filtering and the two budgets

Every emission is gated by two independent budgets:

| Budget | Counts | Purpose |
|--------|--------|---------|
| Scan | Every attribute considered, including dunders and duplicates | Bounds the MRO and dict walk for wide instances |
| Visible | Every attribute emitted | Bounds output size for instances with many user attrs |

In normal mode (`--locals` or `--locals=normal`), names matching
`__\w+__` (start and end with `__` with at least one character
between) are charged against the scan budget but skipped from the
output, and the visible budget caps how many user attributes appear
before the overflow marker fires. Dunder skips mark the cursor
incomplete so the formatter signals that something was hidden.

In verbose mode (`--locals=verbose`), both the dunder filter and the
visible cap are lifted. The scan budget still applies, so an instance
with thousands of attributes will not stall the dump. Verbose is the
mode to reach for when the bug *is* in the interpreter bookkeeping
(a half-initialized type, a custom metaclass, a descriptor whose
dunders matter).

### Special-case repr: `pathlib`

A `pathlib.Path` is technically a user object with `__slots__`, so
the generic path would dump it as `PosixPath(_raw_paths=['/etc',
'hosts'], _str='/etc/hosts', _flavour=...)`, accurate but useless
when what you want to see is just `PosixPath('/etc/hosts')`. The
scalar-printer hook short-circuits these: before the cursor expands,
the renderer walks the type's MRO looking for a class named
`PurePath`, `PurePosixPath`, `PosixPath`, `PureWindowsPath`, or
`WindowsPath` whose `__module__` is exactly `pathlib` or starts with
`pathlib.` (so the standard library matches but `pathlib2` does
not). If both checks pass, the renderer reuses the slot reader to
pull just `_str` (the cached `os.fspath()` result) and falls back to
joining `_raw_paths` with the platform-appropriate separator if
`_str` is unset. The output looks like the normal Python repr:
`PosixPath('/etc/hosts')`.

When the path is shortened, its omitted-character count stays inside the
call, for example `PosixPath('/etc/ho'...(+3))`. A containing list or object
gets its own marker for omitted items or attributes.

The special rendering code lives in `renderer/printers.rs`. Adding a
similar shortcut for another type (a `datetime`, a `Decimal`, or a
domain-specific class) requires a bounded classifier and renderer,
then a call from `build_scalar`. The planner gives special renderers
the same character budget as other scalar values.

---

## Safety

The renderer is designed around the assumption that remote memory is
hostile. The target process may have freed objects, corrupted pointers,
or structures so large that reading them naively would hang the
profiler. The defenses are layered:

**Bounded reads.** Every remote memory read specifies an explicit byte
count derived from known struct sizes and capped slot counts. There are
no open-ended reads.

**Quota enforcement.** The planner checks quotas before issuing any new
remote read. Exhausting any single quota (nodes, edges, depth, fanout,
or characters) stops expansion and marks the subtree as truncated. The
walk always terminates.

**Invalid pointer handling.** Null pointers are rendered as `None` or
skipped. Unreadable addresses produce `<?>`. The pipeline never
dereferences a pointer without handling the failure case.

**Tombstone filtering.** Dict and set cursors explicitly recognize and
skip deleted entries, dummy keys, and hash table tombstones. These are
normal artifacts of CPython's hash table implementation, not errors.

**Overflow-safe arithmetic.** Pointer arithmetic and size calculations
use saturating or checked operations throughout. Corrupted `ob_size` or
`dk_nentries` values cannot cause integer overflow.

**Unknown type degradation.** Objects whose type is not recognized are
rendered as `<typename at 0x...>`. The type name read is bounded (96
bytes), and no further pointer-chasing occurs. This is always safe.

!!! warning "Not a debugger"
    `--locals` reads a snapshot of memory at one instant. It does not
    evaluate Python expressions, call `__repr__`, or execute any code
    in the target. What you see is the raw CPython object state, which
    may differ from what `print()` would show for types with custom
    `__repr__` methods. For built-in types (int, str, list, dict, etc.),
    the output matches Python syntax. For user-defined types, the
    renderer walks instance dicts, split-key dicts, and `__slots__`
    across the MRO and emits the visible attributes as `attr=value`
    pairs; dunders and other interpreter bookkeeping are hidden in the
    default (`normal`) mode, and a per-object attribute cap keeps wide
    instances from drowning the dump. `pathlib.Path` and
    `pathlib.PurePath` get their normal Python repr instead of the
    underlying slot layout. Pass `--locals=verbose` to lift the dunder
    filter and the visible-attribute cap; traversal quotas still apply
    so the dump remains bounded.

---

## Integration with the dump command

The locals pipeline is triggered by `--locals` on `chronon dump`. For
each Python frame in the stack trace, the CLI calls
`read_frame_locals()` with the frame and code object addresses. The
returned bindings are split into arguments and locals, then rendered
under the frame with color coding:

| Type | Color |
|------|-------|
| `None`, `bool` | Magenta |
| `int`, `float` | Yellow |
| `str`, `bytes` | Green |
| `list`, `tuple`, `dict`, `set` | Bright blue |
| Unknown / generic | Default terminal color |

Variable names are displayed in cyan. Arguments and locals are shown
in separate labeled groups, and the output uses the same visual
connectors (`│`) as the rest of the stack dump to maintain continuity.
The effect is that variable values appear as natural annotations on
each frame, without disrupting the overall structure of the dump.

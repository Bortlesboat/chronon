# Local variable inspection

`chronon dump --locals` reads Python values from target memory and shows bounded previews.
`--locals=verbose` increases the capture limits and reduces display truncation.
Neither mode executes Python methods, getters, or `__repr__` in the target.
For command examples, see [Inspect local variables](../guide/how-to.md#how-to-inspect-local-variables).

## Acquisition and display

The engine captures typed, owned data before the CLI formats it.
The value formatter has no process handle, read callback, or source-file provider.
It can format a captured value after the reader closes or the target exits.
Terminal width and color do not change the capture policy or cause another read.
Separate captures can still differ if the target changes between reads.

The main components are:

| Component | Responsibility |
| --- | --- |
| [Frame reader](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/locals/mod.rs) | Select local slots or namespace entries and capture each variable. |
| [Value readers](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/locals/values/mod.rs) | Decode supported Python layouts and return typed facts. |
| [Capture builder](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/capture/builder.rs) | Build one bounded occurrence table for each variable. |
| [Owned data](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/preview.rs) | Store values, child indexes, and incomplete-data status. |
| [Value formatter](https://github.com/hudson-trading/chronon/blob/main/src/cli/value_render/render.rs) | Select display syntax, escapes, and line layout. |
| [Variable sections](https://github.com/hudson-trading/chronon/blob/main/src/cli/commands/dump_locals/value_format.rs) | Place variables in argument, local, or global sections. |

## Owned values

Each `Variable` owns a name, an argument flag, and a `CapturedValue`.
A `CapturedValue` contains a root index and a flat vector of `ValueEntry` records.
Each record contains a scalar or a container with child indexes.
A child item represents one value, one attribute, or one dictionary key/value pair.

Published values expose shared access only.
Their indexes refer to later records in the same table.
The public constructor checks indexes and rejects backward edges.
The capture builder establishes this order as it adds records.
It transfers the finished vector without a second graph conversion.

Each appearance of an object has its own occurrence record.
Aliases can therefore have different depth cuts and different displayed prefixes.
They share one immutable observation within that variable capture.
The observation contains scalar data or a child prefix and its completion status.
It also retains read failures, so a later alias does not retry the failed read.
An output limit or depth cut does not become an object observation.

## Capture order

The builder processes one breadth-first layer at a time.
It checks ancestor cycles before depth limits.
A repeated address on the ancestor path produces a recursion status.
A repeated address elsewhere is an alias, not a cycle.

For each parent, the reader first obtains its bounded child prefix.
The builder then attempts to add that parent's first child immediately.
Further rounds attempt one logical child per active parent, in layer order.
A finished parent or a parent with a denied admission leaves the rounds.
All rounds in the layer finish before the builder reads the new child records.

A dictionary pair consumes two occurrence credits in one admission.
The builder publishes both child indexes together.
It never publishes half a pair.
The pending-parent vector retains its allocation between layers.
Its growth and each attempted child admission consume budget.

These rounds control logical admission order only.
Child-prefix reads remain synchronous and can require many physical reads.
An early parent can exhaust work or storage before a later parent gets a child.
The policy does not promise equal work, bytes, completed values, or branch shares.
It also does not allocate equal shares across variables, frames, or threads.

At the depth limit, the builder does not open an uncached container's children.
That occurrence retains an unverified depth status.
It does not claim that the container is empty.
A cached observation can supply known facts without another child read.

## Budgets and limits

[CaptureBudget](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/capture/budget.rs) tracks three cumulative quantities:

- Work: requested read bytes and explicit scan or admission steps.
- Storage: admitted buffers, records, cache growth, and logical scalar payloads.
- Occurrences: output records, with a separate record for each alias appearance.

Each successful charge reduces the value, frame, and dump allowances.
A new value or frame can use only the remaining outer allowance.
Failed reads and discarded allocations do not refund charges.
The dump allowance covers all captured threads and interpreters in that operation.

Storage charges include full replacement buffers when containers grow.
Shared string payloads still consume a logical payload charge for each occurrence.
This charge also bounds later display expansion.
The counters are conservative application units, not measured RSS or elapsed time.
They do not prove an exact allocator-byte bound for the whole process.

The current default resource limits are:

| Scope | Normal work / storage | Verbose work / storage | Normal / verbose occurrences |
| --- | --- | --- | --- |
| One value | 33,554,432 units / 32 MiB | 134,217,728 units / 128 MiB | 16,384 / 131,072 |
| One frame | 67,108,864 units / 64 MiB | 536,870,912 units / 512 MiB | 262,144 / 2,097,152 |
| Whole dump | 67,108,864 units / 64 MiB | 536,870,912 units / 512 MiB | 262,144 / 2,097,152 |

The frame cap currently equals the dump cap.
A frame therefore cannot restore capacity that earlier frames consumed.
Per-value limits provide a ceiling, not a reserved share.

[ValuePolicy](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/locals/values/mod.rs) also limits data shape:

| Limit | Normal | Verbose |
| --- | ---: | ---: |
| Scalar code points or bytes | 256 | 1,048,576 |
| Name code points | 96 | 65,536 |
| Container items | 16 | 16,384 |
| Visible object attributes | 10 | 16,384 |
| Attribute candidates | 40 | 65,536 |
| Depth limit, with root at zero | 3 | 3 |
| Namespace entries | 16,384 | 65,536 |
| Namespace candidates | 65,536 | 262,144 |

Normal namespace values use smaller limits: 160 scalar units, eight items, four attributes, 16 attribute candidates, and depth two.
These limits apply to module and class namespaces.
Verbose namespace values use the full verbose policy.
Normal mode excludes dunder names from namespaces and object attributes.

A child-prefix cap also accounts for the remaining occurrence credits.
Dictionary entries require two credits each.
After the cap, the reader attempts a charged end probe or lookahead.
A failed probe cannot prove completion, even when every stored child fits.
Independent scan and work bounds still apply to hidden or deleted entries.

## Missing data and display markers

`MissingData` records what the capture established:

| State | Meaning |
| --- | --- |
| `None` | The relevant source ended successfully. |
| `Count(n)` | Exactly `n` source units are absent. |
| `Unknown` | More data exists, but its count is unknown. |
| `Unverified(reason)` | The reader could not establish complete coverage. |

Reasons include read failure, invalid data, and work, storage, occurrence, scan, or depth limits.
Display truncation adds omissions and preserves an unverified source status.
An exact count from a container header does not override a failed end check.
A complete cached prefix also does not imply that every occurrence displays it in full.

The formatter uses `...(+N)` for known omissions when space permits.
It abbreviates large counts and uses `...` when the count or space is insufficient.
Scalar failures use `<?>`.
Ancestor cycles use `<recursion>`.

Incomplete frame capture adds `...: locals incomplete` or `...: globals incomplete`.
A separate notice identifies exhaustion of the format allowance.
The data retains stop reasons even when several reasons share one display marker.

## Python data and frame rules

The frame reader uses validated `co_flags` to select optimized local slots or a namespace dictionary.
The argument boundary includes positional arguments, keyword-only arguments, `*args`, and `**kwargs`.
It reads at most 1,024 optimized local slots.
Null slots, hidden slots, and unsupported slot kinds do not produce variables.
An unreadable name can produce a bounded `local_N` name with incomplete status.

[Cell setup](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/locals/cell_setup.rs) checks the supported CPython 3.13–3.15 initialization prefix.
The instruction position determines whether `MAKE_CELL` or `COPY_FREE_VARS` preceded the capture.
A pre-initialization argument can itself contain a cell object and must retain that value.
The reader unwraps only a proven initialized cell with a supported layout.
An ambiguous instruction position produces an unavailable value.
Free-threaded frames use the active bytecode array.

The [thread reader](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-unwind/src/python/locals.rs) keeps local results aligned with selected Python frames.
It reserves the result vector before frame reads.
If that reservation fails, the CLI marks absent results as incomplete.

The reader excludes synthetic frames and uses the same frame eligibility rules as the stack walk.
Its walk stops after 4,096 live frame records.
Display filters do not shift a later frame's variables onto an earlier frame.

Object attributes combine supported instance dictionaries and member slots.
Class lookup uses full names and method resolution order before display truncation.
The first class definition determines descriptor precedence.

A computed data descriptor blocks an instance value with the same name.
Computed attributes are outside the stored-field preview and do not imply missing stored fields.
A failed read of a supported member still marks the preview incomplete.
Incomplete ancestry cannot prove that an otherwise unseen instance attribute is unshadowed.
The lookup caps are 64 MRO entries and 512 class candidates.

Class objects show their own stored namespace.
This capture does not call metaclass getters or resolve inherited class attributes.
Normal mode marks stored namespace entries that its dunder filter hides.
Built-in objects without a recognized instance dictionary retain a typed address preview.

`PythonString` stores Python code points and lone surrogates in shared immutable storage.
A surrogate does not become replacement text or a combined scalar.
Byte values and C type names retain their original bytes.
Float values retain their IEEE-754 bits.
The formatter applies quotes and escapes once, after capture.
Unsupported values can use a typed address preview or an unavailable status.

The [path reader](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-python-engine/src/objects/locals/values/paths.rs) captures semantic pathlib data.
It uses `_str` when available and otherwise requires all raw segments for normalization.
A missing segment can change the root, so a partial join is invalid.
Case conversion for non-ASCII Windows drives requires compatible Unicode tables.
The CLI selects display separators and escapes from the captured path flavor.

## Pure display and source text

The CLI resolves width and color before it calls the formatter.
The default width is 120 columns.
`COLUMNS` selects a value from 80 through 240.
Width probes use captured data and stop when the next unit cannot fit.
The formatter tracks display truncation separately from source omissions.
Verbose output remains subject to finite capture and format allowances.

One formatter allowance covers the dump.
Failed probes and discarded fragments consume this allowance.
Its work and byte caps each equal `128 * capture_storage_limit + 2048 * capture_occurrence_limit`.
The formatter reserves buffer capacity as needed, not this entire allowance at once.

Each token reserves space for color escapes before content admission, in either color mode.
Thus color does not change which content fits the byte allowance.
The formatter never changes the capture budget or asks the engine to recapture data.

[SourceProvider](https://github.com/hudson-trading/chronon/blob/main/src/cli/source.rs) obtains requested source text before the frame formatter runs.
It returns an owned `SourceSnapshot` with no filesystem or process capability.
Acquisition allows 8 MiB in total, at most 1,024 paths, and 1 MiB per file plus an end probe.
Path metadata and the line index consume the same source allowance.

Incomplete files retain only complete lines.
Files with invalid UTF-8 retain complete valid lines before the first invalid line.
The formatter uses the line index to read only the requested context.
Source display has its own 8 MiB allowance.

# Binary Profile Format

Chronon includes a compact binary file format for storing profiling data.
This page describes the format's structure and the design decisions behind
it. For when to choose this format in normal usage, see
[Guide: Output Formats](../guide/concepts.md#output-formats).

## Overview

A sampling profiler can generate enormous amounts of data. A typical
profiling session sampling at 1000 Hz for 60 seconds produces 60,000
samples. Each sample contains a full call stack, often 20-50 frames deep,
and each frame includes a filename, function name, and line number. In a
text-based format like collapsed stacks, this would mean repeating the
same long file paths and function names thousands of times.

The binary format addresses this through two strategies:

1. **Deduplication.** Strings and frames are stored once in lookup tables,
   then referenced by small integer indices. A 100-character file path
   that appears in 50,000 samples is stored exactly once, not 50,000
   times.

2. **Compact encoding.** Variable-length integers (varints) encode small
   values in fewer bytes. Since most indices are small (under 128), they
   typically need only one byte instead of four.

Together with optional zstd compression, these techniques reduce file
sizes by orders of magnitude compared to text formats (see
[Size Efficiency](#size-efficiency) for detailed comparisons) while also
enabling faster I/O.
The producer-side performance constraints behind this design are covered in
[Profiling Fast](profiling-fast.md).

!!! note "Relationship to CPython's binary format"
    This format shares the same design philosophy as the binary format
    described in CPython's
    [profiling binary format documentation](https://github.com/python/cpython/blob/main/InternalDocs/profiling_binary_format.md).
    Both use deduplication, varint encoding, delta-compressed timestamps,
    and the same stack encoding types. Chronon's format is a superset
    that adds native frame support and additional position fields.

---

## Variable-Length Integer Encoding

Before describing the file layout, it is important to understand the
varint encoding used throughout the format. Nearly every variable-size
field is encoded as either an unsigned or signed varint.

### Unsigned varint (LEB128)

The format uses LEB128 (Little Endian Base 128), the same encoding used
by Protocol Buffers, DWARF debug info, and WebAssembly. Each byte
carries 7 bits of payload data in its low bits; the high bit (bit 7)
is a **continuation flag** that signals whether more bytes follow:

```
Bit layout of each byte:

  ┌─── continuation: 1 = more bytes follow, 0 = this is the last byte
  │
  ▼
 [C b6 b5 b4 b3 b2 b1 b0]
      └──────────────────┘
         7 bits of data
```

Bytes are read sequentially. The 7-bit payloads are concatenated
starting from the least significant bits. Decoding stops when a byte
with the continuation bit clear (0) is encountered.

**Encoding algorithm** (pseudocode):

```
encode_leb128(value):
    while value >= 0x80:
        emit byte: (value & 0x7F) | 0x80   # low 7 bits + continuation
        value >>= 7
    emit byte: value                         # final byte, no continuation
```

**Decoding algorithm** (pseudocode):

```
decode_leb128():
    result = 0
    shift  = 0
    loop:
        byte = read_next_byte()
        result |= (byte & 0x7F) << shift
        if (byte & 0x80) == 0:
            return result
        shift += 7
```

**Byte cost by value range:**

| Value range     | Bytes needed | Notes                              |
|-----------------|--------------|------------------------------------|
| 0 -- 127        | 1            | Most frame/string indices          |
| 128 -- 16,383   | 2            | Typical for profiles with <16K unique frames |
| 16,384 -- 2,097,151 | 3        | Large profiles                     |
| 2,097,152+      | 4+           | Rare in practice                   |

The maximum encoding length is 10 bytes (for 64-bit values:
ceil(64 / 7) = 10).

**Worked examples:**

The value **300** (binary: `1 0010 1100`):

```
Step 1: 300 >= 128, so emit low 7 bits with continuation:
        300 & 0x7F = 0x2C, set high bit → 0xAC
        300 >> 7 = 2

Step 2: 2 < 128, so emit final byte:
        0x02

Result: [0xAC, 0x02]

Verification: (0x2C) | (0x02 << 7) = 44 + 256 = 300 ✓
```

The value **0** encodes as a single byte `[0x00]`. The value **127**
encodes as `[0x7F]`. The value **128** encodes as `[0x80, 0x01]`
(7 zero bits with continuation, then 1).

### Signed varint (zigzag + LEB128)

Signed integers present a problem: in two's complement, -1 is
represented as all-ones (`0xFFFFFFFF` for 32-bit), which would require
5 bytes in LEB128. Since negative values like -1 are common sentinels
in this format (meaning "no line number" or "no column"), this would be
wasteful.

**Zigzag encoding** solves this by mapping signed integers to unsigned
integers so that values with small *magnitude* (whether positive or
negative) produce small unsigned values:

```
Signed    Zigzag (unsigned)
──────    ─────────────────
   0   →   0
  -1   →   1
   1   →   2
  -2   →   3
   2   →   4
  -3   →   5
   3   →   6
  ...     ...
```

The formulas:

```
encode:  zigzag = (value << 1) ^ (value >> (N-1))   # N = bit width (31 for i32, 63 for i64)
decode:  value  = (zigzag >> 1) ^ -(zigzag & 1)
```

The `(value >> 31)` is an *arithmetic* right shift that produces
all-ones for negative values and all-zeros for positive, effectively
creating a sign-extension mask that is XORed against the shifted value.

After zigzag mapping, the unsigned result is encoded with standard
LEB128. This means:

| Signed value | Zigzag | LEB128 bytes |
|--------------|--------|--------------|
| 0            | 0      | 1 (`0x00`)   |
| -1           | 1      | 1 (`0x01`)   |
| 1            | 2      | 1 (`0x02`)   |
| -2           | 3      | 1 (`0x03`)   |
| 63           | 126    | 1 (`0x7E`)   |
| -64          | 127    | 1 (`0x7F`)   |
| 64           | 128    | 2 (`0x80, 0x01`) |

All values from -64 to 63 fit in a single byte. This covers virtually
all line numbers, column deltas, and sentinel values seen in practice.

### Where varints are used

Throughout this document, fields marked `varint` use unsigned LEB128 and
fields marked `svarint` use zigzag + LEB128. Fixed-size fields
(`u8`, `u32`, `u64`) are always stored in little-endian byte order. The
critical distinction: varints are byte-order independent (they encode
one byte at a time), while fixed-size fields depend on endianness.

---

## File Layout

The file consists of five sections, written in order:

```
+------------------+  Offset 0
|     Header       |  64 bytes (fixed)
+------------------+  Offset 64
|                  |
|   Sample Data    |  Variable size (optionally compressed)
|                  |
+------------------+  string_table_offset
|   String Table   |  Variable size
+------------------+  frame_table_offset
|   Frame Table    |  Variable size
+------------------+  metadata_offset (optional; 0 = absent)
|  Capture Meta    |  Variable size
+------------------+  file_size - 32
|     Footer       |  32 bytes (fixed)
+------------------+  file_size
```

The capture-metadata section is optional. When `metadata_offset` in the header
is 0 it is absent and the frame table runs directly up to the footer.

This layout is designed for streaming writes during profiling. The
profiler cannot know in advance how many unique strings or frames it will
encounter, so these tables must be built incrementally and written at the
end.

The header comes first so readers can quickly validate the file and locate
the metadata tables. Sample data follows immediately after the header,
allowing the writer to stream samples directly to disk (or through a
compression stream) without buffering the entire dataset in memory.

The string and frame tables are placed after the sample data because they
grow as new unique entries are discovered during profiling. By deferring
their output until finalization, the writer avoids the complexity of
reserving space or rewriting portions of the file.

The footer at the end contains counts needed to allocate arrays before
parsing the tables. It sits at a fixed offset from the end of the file
(`file_size - 32`), so readers can locate it with a single seek without
first reading the header.

---

## Header

The header is always exactly 64 bytes, using little-endian byte order:

```
 Offset   Size   Type      Description
+--------+------+---------+----------------------------------------+
|    0   |  4   | uint32  | Magic number (0x54414348 = "TACH")     |
|    4   |  4   | uint32  | Format version (currently 4)           |
|    8   |  4   | bytes   | Python version (major, minor, micro,   |
|        |      |         | reserved)                              |
|   12   |  8   | uint64  | Start timestamp (microseconds)         |
|   20   |  8   | uint64  | Sample interval (microseconds)         |
|   28   |  4   | uint32  | Total sample count                     |
|   32   |  4   | uint32  | Thread count                           |
|   36   |  8   | uint64  | String table offset                    |
|   44   |  8   | uint64  | Frame table offset                     |
|   52   |  4   | uint32  | Compression type (0=none, 1=zstd)      |
|   56   |  8   | uint64  | Metadata offset (0 = no metadata)      |
+--------+------+---------+----------------------------------------+
```

The magic number `0x54414348` spells "TACH" in ASCII (bytes
`54 41 43 48` in big-endian, stored as `48 43 41 54` in the file due to
little-endian byte order). It is also used as an **endianness marker**:
when read on a system with different byte order than the writer, the
value appears as `0x48434154` instead of `0x54414348`, and the reader
uses this to detect cross-endian files and automatically byte-swap all
multi-byte integer fields during parsing.

The **format version** is currently 4. Version 4 adds the optional
capture-metadata section pointed to by `metadata_offset` (see
[Capture Metadata](#capture-metadata)); version 3 (which reserved these eight
header bytes as zeros) is still accepted and simply carries no metadata. Each
frame carries a `kind` byte (Python vs native) and every sample record carries
a `process_id` field so subprocess captures can be merged into a single file.
The reader accepts versions 3 and 4.

The **metadata offset** points at the optional capture-metadata section, or is
0 when the profile carries no metadata (always the case for version-3 files).

The **Python version** field records the major, minor, and micro version
of the Python interpreter that was profiled (e.g., `[3, 13, 1, 0]` for
Python 3.13.1). The fourth byte is reserved. This allows analysis tools
to detect version mismatches when replaying data collected on a different
Python version.

!!! info "Placeholder header"
    The header is written as 64 zero bytes when profiling starts, then
    overwritten with actual values during finalization. This requires the
    output stream to be seekable, which is acceptable since the format
    targets regular files rather than pipes or network streams.

---

## Sample Data

Sample data begins at offset 64 and extends to `string_table_offset`.
When compression is enabled, this entire region is a zstd-compressed
stream. Otherwise it contains raw encoded records.

### Why delta compression?

Profiling data is highly repetitive. A thread that sits in a hot loop
produces thousands of consecutive samples with the same call stack. Even
when the stack changes, typically only the top few frames differ while
the bottom of the stack (the `main` -> `app` -> `handler` path) remains
the same. The binary format exploits this by encoding each sample
relative to that thread's previous sample rather than repeating the
entire stack.

Delta compression is applied independently per thread: each thread
maintains its own previous timestamp and previous stack. When the reader
encounters a record for thread T, it looks up T's decoder state to
resolve the deltas.

### Timestamp deltas

Timestamps are stored as deltas relative to the thread's previous
sample. The first sample for each thread uses a delta relative to the
profile's `start_timestamp` from the header. Each subsequent sample
stores only the difference from its predecessor:

```
absolute_timestamp = previous_timestamp + delta
```

Since the profiler samples at a regular interval (e.g., 1000 us), most
deltas cluster around that interval and encode compactly as 1-2 byte
varints. A 1000 us delta needs only 2 bytes (`0xE8, 0x07`) instead of
8 bytes for an absolute timestamp.

### Stack ordering

All stacks are stored **innermost-first** (also called leaf-first). The
frame at index 0 is the currently executing function (the leaf), and
the last frame is the outermost caller (e.g., `main` or `<module>`).

For example, the call chain `main() -> process() -> validate()` is
stored as `[validate, process, main]`. This convention matches the order
in which frames are typically walked from the stack pointer.

### Status flags

Each sample includes a 1-byte status field that records the thread's
state at the moment it was sampled. The byte is a bitfield:

| Bit | Mask   | Name           | Meaning                                    |
|-----|--------|----------------|--------------------------------------------|
| 0   | `0x01` | `HAS_GIL`     | Thread holds the GIL                       |
| 1   | `0x02` | `ON_CPU`       | Thread is actively running on a CPU core   |
| 2   | `0x04` | `UNKNOWN`      | Thread state could not be determined       |
| 3   | `0x08` | `GIL_REQUESTED`| Thread is waiting to acquire the GIL       |
| 4   | `0x10` | `HAS_EXCEPTION`| Thread has a pending exception             |
| 5   | `0x20` | `IN_GC`        | Interpreter is in garbage collection       |
| 6-7 |        |                | Reserved (zero)                            |

Multiple flags can be set simultaneously. For example, a thread that
holds the GIL and is on-CPU would have status `0x03`
(`HAS_GIL | ON_CPU`). A thread whose state could not be read (e.g., it
exited between sampling and stack walking) has status `0x04` (`UNKNOWN`).

### Record structure

Each sample record begins with a fixed-size 13-byte header identifying
the source process and thread, followed by encoding-specific fields:

```
+----------+----------+----------+----------+----------+----------+----------+----------+
|                                  thread_id (u64)                                      |
+----------+----------+----------+----------+----------+----------+----------+----------+
|              process_id (u32)             | encoding |
+----------+----------+----------+----------+----------+
```

The **thread ID** is the OS-level native thread ID (e.g., from
`gettid()` on Linux). It uses a fixed 8-byte encoding (rather than a
varint) because thread IDs can be large, unpredictable values, and the
fixed width simplifies parsing since the reader always knows where each
field begins.

The **process ID** is the OS-level PID of the process the sample came
from. When subprocess profiling merges samples from multiple processes
into a single binary file, this field preserves which PID each sample
belongs to so replay can keep them visually separated. For single-process
captures, every record carries the same value. Fixed 4-byte encoding.

Encoder state (timestamp delta base, previous stack for delta encoding,
RLE accumulator) is keyed by `(thread_id, process_id)` so that samples
from different processes never share or contaminate each other's delta
chains.

The **encoding** byte selects which of the four delta compression
strategies was used for this record:

| Code | Name    | Description |
|------|---------|-------------|
| 0x00 | Repeat  | Run-length encoding: identical stack repeated N times |
| 0x01 | Full    | Complete stack (first sample from a thread, or no similarity to previous) |
| 0x02 | Suffix  | Shares N frames from bottom of previous stack, adds new frames at top |
| 0x03 | PopPush | Removes M frames from top of previous stack, adds N new frames |

### Encoding formats

In the diagrams below, border styles indicate field sizing:

```
─── fixed-size       ═══ variable-size (varint)       ~~~ repeated/array
```

**Repeat (0x00)** is used when a thread's call stack hasn't changed
between consecutive samples. Rather than re-encoding the same stack, the
writer batches these identical samples into a single record with a count.
Each sample in the group still gets its own timestamp delta and status
byte, stored as interleaved pairs:

```
+========+
| count  |
| varint |
+========+
Repeated count times:
  +===========+--------+
  | ts_delta  | status |
  |  varint   |   u8   |
  +===========+--------+
```

The stack is inherited from this thread's previous sample. This encoding
is by far the most common in practice, since hot loops produce long runs
of identical stacks.

The repeat run is **bounded at 4096 samples per record**. A single
thread spinning on the same stack for an entire profiling session would
otherwise produce a single, unbounded record that the replay path
cannot stream incrementally; capping the run length lets the writer
emit a fresh record after every 4096-sample window and lets replay
deliver progress and bounded memory usage. A long steady-state run
becomes a sequence of full-length Repeat records followed by a short
trailing one.

**Full (0x01)** encodes a complete call stack from scratch. It is used for
the first sample from a thread, or when the stack has changed so much
that delta encoding would not save space:

```
+===========+--------+============+~~~~~~~~~~~~~~~~~~~~~+
|  ts_delta | status | stack_depth|    frame_indices     |
|  varint   |   u8   |   varint   |      varint[]        |
+===========+--------+============+~~~~~~~~~~~~~~~~~~~~~+
                                    stack_depth entries
```

Each `frame_index` is an unsigned varint indexing into the frame table.

**Suffix (0x02)** is used when a function call has added frames to the
top of the stack while the bottom remains the same. For example, if a
thread was in `main -> handler` and then called into
`main -> handler -> process -> validate`, the bottom two frames are
shared and only the new top frames need to be encoded:

```
+===========+--------+============+==========+~~~~~~~~~~~~~~~~~~~~~+
|  ts_delta | status | shared_cnt | new_cnt  |     new_frames      |
|  varint   |   u8   |   varint   |  varint  |      varint[]       |
+===========+--------+============+==========+~~~~~~~~~~~~~~~~~~~~~+
                                                new_cnt entries
```

The reconstructed stack is `[new_frames..., shared_frames_from_prev...]`
(innermost-first).

**PopPush (0x03)** handles the general case where some frames were
returned from (popped) and different frames were called into (pushed).
This is common when execution moves between branches of the call tree:

```
+===========+--------+==========+============+~~~~~~~~~~~~~~~~~~~~~+
|  ts_delta | status | pop_cnt  | push_cnt   |     new_frames      |
|  varint   |   u8   |  varint  |   varint   |      varint[]       |
+===========+--------+==========+============+~~~~~~~~~~~~~~~~~~~~~+
                                                push_cnt entries
```

To reconstruct the stack: take the previous stack, remove the first
`pop_cnt` frames (the innermost ones), then prepend the `new_frames`.

### Encoding selection

The encoder chooses the most compact encoding automatically. It compares
each new stack against the thread's previous stack by scanning from the
outermost frame (end of array) inward to count shared suffix frames:

```
Previous: [leaf_A, mid_A, base]     (innermost-first)
Current:  [leaf_B, mid_B, base]     (innermost-first)
                            ↑
                     1 shared frame at the bottom
```

Based on the comparison:

- **Identical** stacks → Repeat (buffered for RLE)
- **No shared suffix** → Full
- **Shared suffix, no pops needed** (only new frames added at top) → Suffix
- **Shared suffix >= 50% of smaller stack** → PopPush
- **Shared suffix < 50%** → Full (delta overhead not worth it)

---

## String Table

The string table stores deduplicated UTF-8 strings, primarily filenames
and function names. It begins at `string_table_offset` and contains
entries in the order they were first encountered during writing:

```
+========+~~~~~~~~~~~~~+
| length |    data      |
| varint |    bytes     |
+========+~~~~~~~~~~~~~+
(repeated for each string)
```

The first unique filename gets index 0, the second gets index 1, and so
on. Length-prefixing (rather than null-termination) allows strings
containing null bytes and enables readers to allocate exact-sized buffers.
The varint length encoding means short strings (under 128 bytes) need
only one length byte.

**Example:** the string `"test.py"` (7 bytes) is stored as:

```
[0x07] [74 65 73 74 2E 70 79]
  │          └─ UTF-8 bytes of "test.py"
  └─ length = 7 (single-byte varint)
```

A longer path like `"/usr/lib/python3.13/importlib/__init__.py"` (41
bytes) still needs only 1 byte for the length (`0x29`), since 41 < 128.

---

## Frame Table

The frame table stores deduplicated frame entries. Each unique combination
of (kind, filename, function name, line number, column, opcode) gets one
entry:

```
+------+=============+=============+========+================+========+=================+--------+
| kind | filename_idx| funcname_idx| lineno |end_lineno_delta| column |end_column_delta | opcode |
|  u8  |   varint    |   varint    | svarint|    svarint     | svarint|     svarint     |   u8   |
+------+=============+=============+========+================+========+=================+--------+
(repeated for each frame)
```

The **kind** byte distinguishes Python frames from native (C/C++/Rust)
frames when reconstructing hybrid profiles:

| Code | Kind   | Description |
|------|--------|-------------|
| 0x00 | Python | Frame from CPython's interpreter (with source-level location) |
| 0x01 | Native | Frame from a C/C++/Rust binary or shared library |

The `filename_idx` and `funcname_idx` fields are unsigned varint indices
into the string table, providing an additional layer of deduplication.
Many functions share the same filename, so storing a small index rather
than repeating the full path saves considerable space.

Binary recordings preserve function names and source lines, including generated
function names after the target exits. They do not store native program counters,
symbol offsets, or a module name separate from the source filename. Replay uses
the stored filename as the module and zero for the missing addresses and offsets.
Current source encoding stores only Python start lines; native columns are
preserved when available.

Position end values use **delta encoding** relative to the start values:

- `end_lineno = lineno + end_lineno_delta`
- `end_column = column + end_column_delta`

Since most expressions span a single line, `end_lineno_delta` is usually
0, which zigzag-encodes to `0x00` (one byte). Similarly,
`end_column_delta` is typically 5-20, also encoding to one byte. This
saves 1-2 bytes per frame compared to storing absolute values.

When `lineno` or `column` is a sentinel (-1, meaning "not available"),
the corresponding delta is stored as 0 and the end value is
reconstructed as -1 regardless of the delta. This avoids encoding
meaningless deltas for synthetic frames.

**Line numbers and columns** use signed varint (zigzag + LEB128) to
handle sentinel values. Synthetic frames (frames that don't correspond
to Python source code, such as C extension boundaries) use -1 to
indicate the absence of a source location. With zigzag encoding, -1
maps to unsigned 1, which encodes as a single byte `0x01`. Without
zigzag, -1 as a 32-bit signed integer would be `0xFFFFFFFF`, requiring
5 bytes in LEB128.

The **opcode** field is a fixed single byte storing the Python bytecode
opcode (0-254) that was executing when the sample was taken. The
sentinel value 255 (`0xFF`) means no opcode was captured. This enables
instruction-level profiling where multiple bytecode instructions on the
same source line can be distinguished.

**Worked example:** a frame for `test.py:main` at line 42, spanning
lines 42-42, columns 4-18, executing opcode 100:

```
filename_idx  = 0   → varint [0x00]              (1 byte)
funcname_idx  = 1   → varint [0x01]              (1 byte)
lineno        = 42  → zigzag(42)=84  → [0x54]   (1 byte)
end_lineno_Δ  = 0   → zigzag(0)=0   → [0x00]   (1 byte)
column        = 4   → zigzag(4)=8   → [0x08]   (1 byte)
end_column_Δ  = 14  → zigzag(14)=28 → [0x1C]   (1 byte)
opcode        = 100 → fixed u8       → [0x64]   (1 byte)
                                        Total:    7 bytes
```

Contrast this with storing the same information inline in every sample:
two full path strings plus six integer fields would easily exceed 100
bytes.

!!! info "Typical frame size"
    A frame entry is typically 7-9 bytes: 1-2 bytes each for the string
    indices, 1-2 bytes for lineno, 1 byte each for the deltas, and 1 byte
    for the opcode.

---

## Capture Metadata

The optional capture-metadata section records the host, user, pid, command line,
labels, and OS thread names. It sits between the frame table and the footer, pointed to
by the header's `metadata_offset`; a zero offset means the section is absent. A
nonzero offset promises at least a version byte, so the reader rejects a file
whose offset points at the footer (an empty section) as truncated rather than
treating it as "no metadata".

The section is self-contained. Its strings are length-prefixed UTF-8 encoded
inline using the string table's `varint` and `lpstr` conventions. Metadata can
therefore be parsed without touching the sample data. The first byte is a
section version (currently 2) that lets the layout evolve independently of the
file format version.

```
u8      section_version (= 2)
optstr  profiler_version
varint  process_count ; process_count × {
    varint pid
    optstr host ; optstr user ; optstr command_line ; optstr name
    varint label_count ; label_count × { lpstr key ; lpstr value }
    varint thread_count ; thread_count × { u64 tid ; lpstr name }
}

lpstr  := varint byte_len ; byte_len × UTF-8 bytes
optstr := u8 present (0|1) ; if 1 { lpstr }
```

Each process has a thread count, including zero when no names were recorded.
Thread IDs are nonzero, little-endian `u64` values; duplicate IDs keep the last
name. Version 1 omits the thread counts and names and remains readable. Readers
that only support metadata version 1 reject version 2.

The `optstr` presence byte distinguishes an absent value (`None`) from an empty
string. Labels are stored per process. Duplicate keys use the last value, and
merging captures concatenates the process lists. A label describing the whole
run is present on every process. `chronon replay` and `chronon replay
--merge` round-trip this section; other output formats surface the fields where
their schema allows and otherwise drop them.

---

## Footer

The footer is always exactly 32 bytes, located at the end of the file:

```
 Offset   Size   Type      Description
+--------+------+---------+----------------------------------------+
|    0   |  4   | uint32  | String count                           |
|    4   |  4   | uint32  | Frame count                            |
|    8   |  8   | uint64  | Total file size                        |
|   16   | 16   | bytes   | Checksum (reserved, currently zeros)   |
+--------+------+---------+----------------------------------------+
```

The string and frame counts allow readers to pre-allocate arrays of the
correct size before parsing the tables. Without these counts, readers
would need to either scan the tables twice (once to count, once to parse)
or use dynamically-growing arrays.

The file size field provides a consistency check: if the actual file size
does not match, the file may be truncated or corrupted.

The checksum field is reserved for future use.

---

## Compression

When compression is enabled (compression type 1 in the header), the
sample data region between offset 64 and `string_table_offset` contains
a zstd-compressed stream. The string table, frame table, and footer
remain uncompressed.

This split is deliberate. A tool that only needs to report "this file
contains 50,000 samples of 3 threads" can read the header and footer
without touching the compressed data. It also simplifies the format: the
header's offset fields point directly to the tables rather than to
positions within a decompressed stream.

Profiling data compresses very well (often 5-10x) due to repetitive
patterns: the same small set of frame indices appears repeatedly, and
delta-encoded timestamps cluster around the sampling interval. Zstd's
streaming API allows compression without buffering the entire dataset.
The writer feeds sample data through the compressor incrementally,
flushing compressed chunks to disk as they become available.

The default compression level is 3, balancing compression ratio against
write speed. Higher levels compress more but slow down writing, which
matters because the writer runs during profiling and should not add
significant overhead.

!!! note "Current CLI behavior"
    Chronon's `binary` collector enables zstd compression by default.
    Pass `--binary-compression false` to write uncompressed sample data.

---

## Writing and Reading

### Writing

The write sequence is designed for streaming. The profiler does not need
to know in advance how many samples, strings, or frames it will encounter:

1. Open the output file and write 64 zero bytes as a placeholder header.
2. Initialize empty hash maps for string and frame deduplication.
3. For each sample:
    - Intern any new strings (assign sequential indices).
    - Intern any new frames (assign sequential indices).
    - Encode the sample record using delta compression.
    - Write (or buffer for compression) the encoded bytes.
4. Flush remaining buffered data (including any pending RLE records)
   and finalize compression.
5. Write the string table (length-prefixed strings in index order).
6. Write the frame table (varint-encoded entries in index order).
7. Write the capture-metadata section, if any, and record its offset.
8. Write the footer with final counts and file size.
9. Seek back to offset 0 and overwrite the placeholder with the real
   header (including `metadata_offset`).

### Reading

The read sequence takes advantage of the format's layout to minimize
memory usage and support streaming iteration:

1. Read the 64-byte header. Check the magic number to detect endianness
   and set a `needs_swap` flag if byte-swapping is needed.
2. Seek to `file_size - 32` and read the footer. Use the string and frame
   counts to pre-allocate arrays.
3. Seek to `string_table_offset` and parse the string table.
4. Seek to `frame_table_offset` and parse the frame table.
5. Seek back to offset 64 and read the sample data region. If compressed,
   decompress it.
6. Iterate through sample records, maintaining per-thread decoder state
   (previous timestamp and previous stack) to resolve deltas and
   reconstruct absolute timestamps.

Note that the tables are read *before* the sample data because the
reader needs them to resolve frame indices during iteration. However,
the sample data itself can be iterated lazily -- the reader does not
need to decode all samples at once.

Repeat records expand into multiple samples during iteration, each with
its own timestamp and status.

---

## Byte Order and Portability

The format uses **little-endian** byte order for all fixed-width integer
fields (those in the header, footer, and the `thread_id`/`interpreter_id`
in each sample record), matching the native order of x86 and ARM
processors where most profiling happens.

The reader supports **cross-endian reading**: files written on a
little-endian system can be read on a big-endian system and vice versa.
The magic number doubles as the endianness marker. When it appears
byte-swapped (`0x48434154` instead of `0x54414348`), the reader sets a
flag and swaps all fixed-width fields during parsing.

**Variable-length integers (varints) are byte-order independent.** LEB128
encodes values one byte at a time, always starting from the least
significant bits, so the same byte sequence decodes to the same value
regardless of the platform's native byte order. No special handling is
needed for cross-endian reading of varint-encoded fields.

---

## Size Efficiency

To understand the binary format's efficiency, it helps to compare it
against the other formats Chronon can produce: collapsed stacks (used
internally for flamegraph SVG output), speedscope JSON, and gecko JSON
(Firefox Profiler). The comparison below uses a representative profiling
session: **60 seconds at 1000 Hz** (60,000 samples), with **4 threads**,
an average stack depth of **30 frames**, and **500 unique frames** drawn
from **80 unique source files**.

### Per-sample cost in each format

**Collapsed stacks** (text) store each sample as a full semicolon-
delimited string like `main (app.py:12);handle (server.py:45);parse (util.py:88)`.
Every sample repeats the complete text of every frame:

```
Per frame:  func_name + " (" + basename + ":" + lineno + ")"
            ~12 chars  + 4   + ~15 chars + 1  + ~3     + 1  = ~36 bytes average
Per sample: 30 frames × 36 bytes + 29 semicolons           = ~1,109 bytes
60,000 samples × 4 threads                                 = ~266 MB (uncompressed)
```

There is no deduplication -- the same `main (app.py:12)` string is
repeated verbatim in every sample that includes it. The only saving is
that flamegraph tools aggregate identical stacks before writing, but the
raw collapsed representation is inherently redundant.

**Speedscope JSON** improves on this with a shared frame table. Frames
are defined once as JSON objects (`{"name":"main","file":"app.py","line":12}`),
and samples reference them by integer index. However, the per-sample
overhead remains significant because every sample is a JSON array of
integers with separators:

```
Shared frame table:  500 frames × ~55 bytes/frame             = ~28 KB (one-time)
Per sample:          [0,12,45,...] = 30 indices × ~3 chars + commas + brackets
                     ≈ 100 bytes per sample
60,000 × 4 threads × 100 bytes                                = ~24 MB
Plus JSON structure, weights array, profile metadata           = ~30 MB total
```

Speedscope's RLE (run-length encoding of identical consecutive stacks)
helps in hot loops, but the JSON encoding of each distinct sample is
still verbose. Integers are decimal ASCII (`"12345"` = 5 bytes for a
value that needs 2 bytes in binary), arrays carry bracket and comma
overhead, and there is no delta encoding between consecutive different
stacks.

**Gecko JSON** (Firefox Profiler) uses per-thread frame, function, and
stack tables with a tree-structured stack encoding where each stack
entry references a parent. This is conceptually similar to delta encoding
and avoids repeating shared prefixes. However, the JSON representation
adds overhead:

```
Per-thread tables:    frame + func + stack arrays (JSON)       = ~50 KB/thread
Per sample:           index into stack table (~4 chars) + timestamp
                      ≈ 15 bytes per sample
60,000 × 4 threads × 15 bytes                                 = ~3.6 MB
Plus table overhead, markers, categories, metadata             = ~5-8 MB total
```

Gecko is more efficient per-sample thanks to its stack tree, but the
JSON encoding still pays ASCII integer costs, separator overhead, and
cannot use binary compression of the sample data region.

**Binary format** combines all the techniques -- deduplication, varint
encoding, delta compression, and optional zstd:

```
String table:  80 files × ~30 bytes + 500 funcs × ~15 bytes   = ~10 KB
Frame table:   500 frames × ~8 bytes                           = ~4 KB
Header+footer:                                                 = 96 bytes

Per sample (typical, Repeat encoding -- identical stack):
    record header:  thread_id(8) + interp_id(4) + encoding(1)  = 13 bytes
    RLE count:      1 byte (varint)
    per-repeat:     ts_delta(2 bytes) + status(1 byte)          = 3 bytes
    amortized:      13/N + 3 bytes per sample (N = run length)

Per sample (typical, Full encoding -- different stack):
    record header:                                              = 13 bytes
    ts_delta + status:                                          = 3 bytes
    stack_depth:    1 byte
    30 frame indices × 1-2 bytes each:                          = ~35 bytes
                                                                = ~52 bytes

Assuming 80% Repeat (run length ~10), 15% Full, 5% Suffix/PopPush:
    Repeat:  48,000 × 3 bytes + 4,800 × 13 bytes headers       = ~206 KB
    Full:     9,000 × 52 bytes                                  = ~468 KB
    Suffix:   3,000 × 25 bytes                                  = ~75 KB
                                                        Total:  = ~750 KB sample data
Plus tables:                                                    = ~14 KB
                                                        Total:  ≈ 764 KB uncompressed
With zstd:                                                      ≈ 80-150 KB compressed
```

### Summary comparison

| Format | Approximate size | Relative to binary |
|--------|------------------|--------------------|
| Collapsed stacks (raw) | ~266 MB | ~1,800x larger |
| Speedscope JSON | ~30 MB | ~200x larger |
| Gecko JSON | ~5-8 MB | ~35-55x larger |
| Binary (uncompressed) | ~764 KB | ~5x larger than compressed |
| Binary (zstd) | ~80-150 KB | **1x (baseline)** |

The exact ratios depend heavily on the workload. Programs with deep,
stable call stacks (e.g., a web server sitting in an event loop) see
the highest Repeat ratios and the largest savings. Programs with
rapidly changing stacks (heavy recursion, many short function calls)
produce fewer Repeat records and more Full/PopPush records, reducing
the advantage to roughly 10-50x over text formats.

### Where the savings come from

The binary format's size advantage is the compounding result of several
independent techniques, each contributing a multiplicative reduction:

| Technique | Typical reduction | How |
|-----------|-------------------|-----|
| String deduplication | 50-200x | Each file path and function name stored once instead of per-sample |
| Frame deduplication | 5-20x | Each unique (file, func, line) tuple stored once as ~8 bytes instead of ~36 bytes of text |
| Varint indices | 2-4x | Frame references are 1-2 bytes instead of 4 bytes (fixed u32) or 1-5 bytes (decimal ASCII) |
| Timestamp deltas | 4x | 2-byte varint delta instead of 8-byte absolute timestamp |
| RLE (Repeat encoding) | 5-20x | Identical consecutive stacks collapsed to 3 bytes per repeat instead of full re-encoding |
| Suffix/PopPush deltas | 2-5x | Only changed frames encoded when stack partially matches |
| Zstd compression | 5-10x | Remaining redundancy (repeated small varints, regular delta patterns) compressed efficiently |

These factors multiply. String deduplication alone turns a 266 MB
collapsed-stack file into a problem that fits in kilobytes of table
data. RLE then eliminates the majority of sample records. Zstd
compresses what remains. The result is a file 1,000-2,000x smaller
than the equivalent text representation.

### I/O and parse performance

Size efficiency translates directly to I/O performance. Reading a
150 KB binary file from an SSD takes under 1 ms. Reading a 30 MB JSON
file requires parsing megabytes of text, allocating thousands of
strings, and building hash tables -- typically 100-500 ms even with
a fast JSON parser. The binary reader can pre-allocate arrays from the
footer counts and decode varints in a tight loop without any string
parsing or memory allocation beyond the initial table arrays.

Writing performance matters too, since the writer runs during profiling
and must not perturb the target application. The binary writer's
per-sample hot path is a hash lookup (to check for RLE) followed by
a handful of varint writes to a buffer -- no string formatting, no
JSON escaping, no heap allocation. This keeps the per-sample overhead
in the sub-microsecond range.

## See also

- [Guide: Output Formats](../guide/concepts.md#output-formats)
- [Guide: CLI Reference](../guide/cli-reference.md)
- [Profiling Fast](profiling-fast.md)
- [Sampling Python](sampling-python.md)

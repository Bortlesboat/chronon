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

2. **Compact encoding.** Small scalar values use variable-length integers
   (varints). Sample frame indices use byte planes, and separate columns
   allow each kind of data to compress independently.

Together with optional zstd compression, these techniques reduce file
sizes by orders of magnitude compared to text formats (see
[Size and Throughput Measurements](#size-and-throughput-measurements) for detailed comparisons) while also
enabling faster I/O.
The producer-side performance constraints behind this design are covered in
[Profiling Fast](profiling-fast.md).

!!! note "Relationship to CPython's binary format"
    This format shares the same design philosophy as the binary format
    described in CPython's
    [profiling binary format documentation](https://github.com/python/cpython/blob/main/InternalDocs/profiling_binary_format.md).
    Both use deduplication, varint encoding, and delta-compressed timestamps.
    Chronon adds native frame support and additional position fields.
    Chronon stores independent columnar sample blocks.

---

## Variable-Length Integer Encoding

Block headers, string-table indices, lengths, timestamps, and stack edits
use unsigned or signed varints. Sample frame indices use the byte-plane
layout described below.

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
| 0 -- 127        | 1            | Small scalar values and string indices |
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
encode:  zigzag = (value << 1) ^ (value >> (N-1))   # N = bit width (32 for i32, 64 for i64)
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

All values from -64 to 63 fit in a single byte.

### Where varints are used

Throughout this document, fields marked `varint` use unsigned LEB128 and
fields marked `svarint` use zigzag + LEB128. The writer stores fixed-size
integers (`u32`, `u64`) in little-endian byte order on every platform.
Varints encode one byte at a time and need no byte swapping.

---

## File Layout

The file sections appear in this order:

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

The writer appends sample blocks during profiling and retains the growing
string and frame tables until finalization. It buffers one sample block,
rather than the full sample history. Finalization writes the tables and
updates the header, so the output must be seekable and readers open a
finalized file.

The string and frame tables are placed after the sample data because they
grow as new unique entries are discovered during profiling. By deferring
their output until finalization, the writer avoids the complexity of
reserving space or rewriting portions of the file.

The footer at the end contains the string and frame counts. It sits at a fixed offset from the end of the file
(`file_size - 32`), so readers can locate it with a single seek without
first reading the header.

---

## Header

The header is always exactly 64 bytes, using little-endian byte order:

```
 Offset   Size   Type      Description
+--------+------+---------+----------------------------------------+
|    0   |  4   | uint32  | Magic number (0x54414348)              |
|    4   |  4   | uint32  | Format version (currently 5)           |
|    8   |  4   | bytes   | Python version (major, minor, micro,   |
|        |      |         | reserved)                              |
|   12   |  8   | uint64  | Start timestamp (microseconds)         |
|   20   |  8   | uint64  | Sample interval (microseconds)         |
|   28   |  4   | uint32  | Total sample count                     |
|   32   |  4   | uint32  | Distinct (pid, tid) pairs in the file  |
|   36   |  8   | uint64  | String table offset                    |
|   44   |  8   | uint64  | Frame table offset                     |
|   52   |  4   | uint32  | Compression type (0=none, 1=zstd)      |
|   56   |  8   | uint64  | Metadata offset (0 = no metadata)      |
+--------+------+---------+----------------------------------------+
```

The numeric magic is `0x54414348`. The writer stores it as bytes
`48 43 41 54` (`HCAT`) on every platform. The reader also accepts bytes
`54 41 43 48` (`TACH`), which select byte-swapped header, footer, and
table-length fields.

The **format version** is 5, the only version the reader accepts. The sample
section stores independent columnar blocks. Compressed table sections add a
decoded-length prefix, described below.

The **metadata offset** points at the optional capture-metadata section, or is
0 when the profile has no metadata.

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

## Sample Data, Version 5

Sample data starts at offset 64 and ends at `string_table_offset`.
The section contains independent blocks. An empty profile contains no blocks.

The implementation is in
[`columnar`](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-formats/src/collectors/binary_format/columnar/mod.rs).
[`header.rs`](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-formats/src/collectors/binary_format/columnar/header.rs)
describes and validates columns;
[`columns.rs`](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-formats/src/collectors/binary_format/columnar/columns.rs)
owns decompression and bit/byte layouts;
[`encoder.rs`](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-formats/src/collectors/binary_format/columnar/encoder.rs)
and [`decoder.rs`](https://github.com/hudson-trading/chronon/blob/main/crates/chronon-formats/src/collectors/binary_format/columnar/decoder.rs)
manage sample state.

Each block has a compact header and six column payloads. The header starts
with a one-byte length that includes the length byte. Its maximum length is
91 bytes. The remaining fields use unsigned LEB128 in this order:

| Field | Value |
|---|---|
| `base: varint u64` | Base timestamp in microseconds |
| `interval: varint u64` | Timestamp prediction interval in microseconds |
| `sample_count: varint u32` | Logical sample count |
| `stream_count: varint u32` | Stream count |
| Six column descriptors | Raw length and storage codec, plus a stored length for zstd |

Each column descriptor is `(raw_length << 2) | codec`, encoded as a `u32` varint.
The low two bits select the codec. Only codec 1 has a second varint for its
stored payload length. Other codecs imply the payload length:

| Codec | Meaning | Length rule |
|---|---|---|
| 0 | Raw bytes | Payload length equals raw length |
| 1 | One zstd frame | Payload length is positive and less than raw length |
| 2 | One repeated byte | Payload length is 1 and raw length exceeds 1 |
| 3 | Reserved | Invalid |

The reader rejects unused header bytes and varints outside their integer range.
All block-header values are byte-order independent.

Codec 1 requires compression type 1 in the file header. Codec 2 works with
either compression option. The writer selects codec 2 for constant columns.
For other columns, it selects zstd only if zstd reduces the payload size.

### Column order

| Column | Content |
|---|---|
| 0 | Stream dictionary: `stream_count` pairs of `(tid: varint, pid: varint)` |
| 1 | One dictionary index per sample, as an unsigned varint |
| 2 | One timestamp residual per sample, as a zigzag varint |
| 3 | A constant status byte, or constant flags plus packed bit planes |
| 4 | Stack edit commands in sample order |
| 5 | New frame indices in stack edit order, stored in byte planes |

Dictionary indices start at zero. Each `(pid, tid)` pair occurs once in the
block dictionary. A thread ID must be nonzero. Process IDs range from 1 through
`i32::MAX`. Column 1 preserves the original sample order across interleaved
processes and threads.

### Exact timestamps

Each stream starts with `previous = base_timestamp - interval`. Arithmetic
uses unsigned 64-bit values modulo 2^64. The encoder calculates:

```text
residual_bits = timestamp - previous - interval
residual = residual_bits interpreted as a signed 64-bit integer
encoded = zigzag(residual)
previous = timestamp
```

The decoder applies the inverse zigzag transform and adds the residual bits
to `previous + interval`. This preserves backward timestamp steps and the full `u64` range. With interval zero, the predictor uses the
previous timestamp. There is no timestamp quantization.

The first sample in each stream predicts the block base timestamp. A block
stores its own interval so an interval change cannot alter earlier samples.

### Status flags

Each decoded status byte records the thread's state at the moment it was
sampled. Its bits have these meanings:

| Bit | Mask   | Name           | Meaning                                    |
|-----|--------|----------------|--------------------------------------------|
| 0   | `0x01` | `HAS_GIL`     | Thread holds the GIL                       |
| 1   | `0x02` | `ON_CPU`       | Thread is actively running on a CPU core   |
| 2   | `0x04` | `UNKNOWN`      | Thread state could not be determined       |
| 3   | `0x08` | `GIL_REQUESTED`| Thread is waiting to acquire the GIL       |
| 4   | `0x10` | `HAS_EXCEPTION`| Thread has a pending exception             |
| 5   | `0x20` | `IN_GC`        | Interpreter is in garbage collection       |
| 6-7 |        |                | Reserved; ignored by the reader            |

Multiple flags can be set simultaneously. For example, a thread that
holds the GIL and is on-CPU would have status `0x03`
(`HAS_GIL | ON_CPU`). A thread whose state could not be read (e.g., it
exited between sampling and stack walking) has status `0x04` (`UNKNOWN`).

A one-byte status column gives the constant status of every sample. Otherwise
it starts with a varying-bit mask and a constant-bit value. These masks must
not overlap. Each set bit in the varying mask has one packed plane, in order
from the lowest status bit to the highest.

Each plane has `ceil(sample_count / 8)` bytes. Bit 0 represents the first
sample, bit 1 the second, and so on. Unused bits in the last byte must be zero.
The decoder combines each sample's varying bits with the constant-bit value.
It expands eight status bytes at a time, then applies the existing status mask.

### Stack edits

Frame indices run from root to leaf. Each stream starts with an empty stack
and requires an initial stack command. Commands use unsigned varints:

```text
0                              reuse the previous stack
1 .. u32::MAX-1                retain command - 1 root frames
  added_frame_count            append this many new indices from column 5
u32::MAX                       copy an earlier range from column 5
  frame_offset                 start index within the block's frame sequence
  frame_count                  number of indices to copy
```

A zero command has no count or frame payload. A prefix command truncates the
previous stack before it appends new frames. A zero-length initial stack uses
command `1, 0`.

A copy command replaces the stack without consuming new frame indices. Its
range must be nonempty and entirely within the indices consumed earlier in
the block. Offsets count frame indices, rather than encoded bytes.

The writer caches at most 256 complete-stack candidates per block. It probes
only stacks of at least eight frames with no shared prefix. A small fingerprint
finds candidates. A full comparison confirms every match. The decoder caches
at most 256 copied ranges and at most 1 MiB of frame indices. It decodes
additional ranges without caching them.

This representation handles repeated stacks even when threads interleave.
It also retains the common root when only the leaf changes. The reader groups
consecutive repeats from one stream into replay batches of at most 4,096
samples. It preserves each timestamp and status byte.

### Frame byte planes

An empty frame column has zero bytes. Otherwise its first byte gives the
index width, from 1 to 4 bytes. The remaining bytes form that many equal
planes: all low bytes first, then all second bytes, and so on. The writer
uses the smallest width that holds the largest index in the block.

For example, indices `[0x0123, 0x0456]` produce `[2, 0x23, 0x56, 0x01, 0x04]`.
The plane order is always least significant byte first, including in a
byte-swapped file. Grouping bytes of the same significance improves zstd
compression and removes per-index varint decoding.

### Block limits and access

A block contains at most 65,536 samples. The total raw column length cannot
exceed 8 MiB. Readers validate these limits before they allocate column buffers.

The sum of each stream's maximum stack depth within the block cannot exceed
2,097,152 indices, or 8 MiB of values. A shorter stack still counts its earlier
maximum because its vector can retain that allocation. This limit prevents
copy commands from multiplying memory use across streams. The writer starts a new block before this limit.
The decoder checks it before each stack change.

The writer normally flushes at a 1 MiB estimate before status packing. It also flushes
at the sample limit, before an interval change, or for a snapshot.

Block headers identify all payload ranges. A reader can skip a block without
decompression and decode any block without earlier stream or stack state.
Frame and string tables remain global. The current cursor reads blocks in
order. It does not provide an indexed seek API or parallel decode workers.

## Table Compression, Version 5

When the file header specifies compression type 1, the string and frame
sections each start with an eight-byte decoded length. The header offsets
give the stored section boundaries. The payload after the length is either:

- Raw table bytes, when payload length equals decoded length.
- A zstd frame, when payload length is shorter than decoded length.

A longer payload is invalid. The writer selects raw storage when zstd does
not reduce the size. Empty tables contain only a zero decoded length.
Compression type 0 has no length prefix.

The entry layouts below describe decoded table bytes. The reader streams
table decompression with an 8 MiB maximum zstd window. It grows allocations
as entries and string bytes arrive, rather than allocating the declared
count or string length in advance. The reader requires complete consumption
of each table and checks the decoded length.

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
containing null bytes. Readers grow buffers as string bytes arrive.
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
+=============+=============+========+================+========+=================+--------+------+
| filename_idx| funcname_idx| lineno |end_lineno_delta| column |end_column_delta | opcode | kind |
|   varint    |   varint    | svarint|    svarint     | svarint|     svarint     |   u8   |  u8  |
+=============+=============+========+================+========+=================+--------+------+
(repeated for each frame)
```

The **kind** byte distinguishes Python frames from native (C/C++/Rust)
frames when reconstructing hybrid profiles:

| Code | Kind   | Description |
|------|--------|-------------|
| 0x00 | Python | Frame from CPython's interpreter (with source-level location) |
| 0x01 | Native | Frame from a C/C++/Rust binary or shared library |
| 0x02 | Kernel | Kernel frame |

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
kind          = 0   → fixed u8       → [0x00]   (1 byte)
                                        Total:    8 bytes
```

Contrast this with storing the same information inline in every sample:
two full path strings plus six integer fields would easily exceed 100
bytes.

!!! info "Typical frame size"
    A frame entry is typically 8-10 bytes: 1-2 bytes each for the string
    indices, 1-2 bytes for lineno, 1 byte each for the deltas, and 1 byte
    for the opcode and kind.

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
name. The reader accepts only metadata section version 2.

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

The string and frame counts specify how many entries the reader must decode.
The reader limits initial allocation and grows tables as entries arrive.

The file size field provides a consistency check: if the actual file size
does not match, the file may be truncated or corrupted.

The checksum field is reserved for future use.

---

## Compression and I/O

Version 5 normally applies zstd level 3 to each nonconstant column when
compression reduces its size. It also compresses string and frame tables at
finalization.

For frame columns of at least 64 KiB, the writer probes two 1 KiB regions from
each byte plane. It compares zstd levels 1 and 3. It selects level 1 only when
the probe retains at least 75% of its bytes and level 3 saves less than 1%.
Low-entropy probes keep level 3, which handles long repeated sequences better.
This policy changes compression effort without changing the wire codec.

Capture metadata, the header, and the footer remain uncompressed.
The header and footer remain available without sample decode.

The writer buffers one block and writes its encoded columns directly to the
output. It does not create an uncompressed sample spool. Finalization writes
the remaining block, tables, metadata, and footer, then updates the header.
A snapshot copies completed blocks without decompression or recompression.

The binary collector stages the output beside the destination. It renames the
file after successful finalization. The collector removes incomplete output
if capture fails.

Both capture and replay enable binary compression by default. This includes
`replay --merge -f binary`. Pass `--binary-compression false` to disable zstd.
Constant columns still use the repeated-byte codec.

The reader loads the shared tables first. It then decodes one sample block at
a time and lends frame slices to the caller. It validates column lengths,
stream indices, frame indices, stack edits, copy ranges, and the total sample count.
It rejects truncated blocks and unused column bytes.

---

## Byte Order and Portability

The writer uses **little-endian** bytes for fixed-width integers,
regardless of the host CPU. The reader also accepts byte-swapped header
and footer integers and compressed-table decoded-length prefixes,
selected by the file magic. Metadata thread IDs remain little-endian.
Frame byte planes retain their least-significant-byte-first order.

**Variable-length integers (varints) are byte-order independent.** LEB128
encodes values one byte at a time, always starting from the least
significant bits, so the same byte sequence decodes to the same value
regardless of the platform's native byte order. No special handling is
needed for cross-endian reading of varint-encoded fields.

---

## Size and Throughput Measurements

The repository includes two reproducible benchmark programs:

```bash
cargo run --release -p chronon-formats --example binary_bench -- /tmp/chronon-bench
cargo run --release -p chronon-formats --example binary_repack -- /tmp/chronon-repack input.bin
```

`binary_bench` generates eight deterministic workloads. Each workload has
262,144 samples. It reports total file size, write time, finalization time,
read time, and a checksum over decoded samples.

`random-stacks` uses correlated frame IDs. `independent-random` generates
each frame ID independently. `alternating-stacks` switches between unrelated
256-frame stacks. `shared-stacks` gives 160 streams the same changing stack.
Run the same program on both revisions to compare formats. Include finalization in the write-time comparison.

`binary_repack` re-encodes input captures with and without zstd. It checks
every sample against the source and preserves capture metadata. The program
accepts only v5 captures and supports Python and native frames. It rejects
kernel frames.

File size and throughput depend on stack depth, stack changes, thread count,
and timestamp variation. Independent blocks limit compression history. Some
captures can therefore produce larger files than a single compressed row stream.
The default favors bounded memory and live-capture cost over maximum zstd level.

Measurements on Linux x86-64 used an AMD Ryzen AI Max+ 395 and Rust 1.98.0.
The baseline was commit `fa2f620c`, with the same benchmark program on both revisions.
Each process was pinned to CPU 3. Times are medians of seven runs, with revision
order reversed on alternate runs. Other work on the shared host affects timing.
File sizes are deterministic.

Write times include sample generation and finalization. Read times include a
checksum over every decoded frame. This table uses default zstd compression
and reports complete file sizes:

| Workload | v4 bytes | v5 bytes | Reduction | Write speedup | Read speedup |
|---|---:|---:|---:|---:|---:|
| `single-stable` | 126,420 | 35,978 | 71.5% | 1.02× | 1.06× |
| `five-cpu` | 534,202 | 240,765 | 54.9% | 1.68× | 3.02× |
| `merge-160` | 617,569 | 241,120 | 61.0% | 1.71× | 3.01× |
| `deep-tail` | 1,361,454 | 240,748 | 82.3% | 3.70× | 12.97× |
| `random-stacks` | 12,884,533 | 7,750,279 | 39.8% | 1.76× | 2.39× |
| `independent-random` | 16,262,017 | 13,038,255 | 19.8% | 4.32× | 3.54× |
| `alternating-stacks` | 915,251 | 237,924 | 74.0% | 3.16× | 12.46× |
| `shared-stacks` | 944,944 | 242,748 | 74.3% | 2.58× | 3.38× |

Median peak RSS for the complete benchmark process was 10.2 MiB for v4 and
12.5 MiB for v5. Without zstd, complete files were 15–98% smaller in these
workloads. Stable-thread write time was approximately unchanged, including
finalization. The other seven compressed workloads wrote and read faster.
These results describe the tested workloads. They do not guarantee gains for every capture.

Each synthetic workload interns 4,096 frames, including frames that the
stable workload never uses. Table compression therefore explains most of
its size reduction. Results from that workload must not predict savings
for a capture with only a small frame table.

The representation was selected through these comparisons:

- Block targets of 256 KiB, 512 KiB, 1 MiB, 2 MiB, and 4 MiB were tested.
  Compared with 1 MiB, the 2 MiB and 4 MiB targets reduced irregular-stack
  file size by 3.4% and 5.1%. Peak process RSS rose from about 12.6 MiB to
  18.2 MiB and 29.4 MiB. The default remains 1 MiB.

- Separate column compression beat one combined zstd frame on the interleaved
  and irregular-stack inputs. Higher zstd levels gave small gains on structured
  inputs at a large increase in compression time. The frame-column probe
  selects level 1 when level 3 has little size benefit.

- Byte planes reduced the irregular frame-index column from 11.9 MB to 7.5 MB
  in the encoding experiment. Bit packing and bit planes lost to byte planes
  on that input. Byte planes also reduced independently random frame IDs.

- Full-stack dictionaries and prefix tries increased stack-column size on
  the deep, irregular, and independently random inputs. A bounded cache of
  complete stacks retained the gain for alternating stacks. It stops probing
  after 256 distinct candidates to limit work on changing stacks.

- Adaptive timestamp averages and absolute phase prediction helped some
  synthetic inputs. On the largest real capture, the timestamp column grew
  from 91,086 bytes to between 114,437 and 298,462 bytes. The writer keeps
  the per-stream interval-residual predictor.

The final optimization pass added compact headers, packed status flags,
stack references, batched frame decoding, and adaptive frame compression.
Compared with the preceding columnar version, stable files became 18.9%
smaller and alternating-stack files became 37.9% smaller. Alternating-stack
reads became 8.9× faster. Independent random writes became 1.59× faster and
reads became 1.94× faster. Peak RSS stayed near 12.5 MiB.

That pass has a tradeoff: deep-tail and shared-stack reads took 6.7% and 8.5%
longer than the preceding columnar version. Both remain faster than v4, as
shown above. The additional stack limit bounds the sum of per-stream peak
depths, including storage retained after a stack becomes shorter.

Eleven real captures retained every decoded sample and their capture metadata
after conversion. The set includes Python, native, free-threaded, merged,
and thread-name captures. These results measure complete compressed files:

| Samples | v4 bytes | v5 bytes | Reduction |
|---:|---:|---:|---:|
| 246,432 | 163,972 | 114,460 | 30.2% |
| 78,641 | 74,914 | 54,275 | 27.6% |
| 8,213 | 23,830 | 17,587 | 26.2% |
| 3,436 | 2,875 | 2,139 | 25.6% |
| 1,825 | 7,868 | 3,803 | 51.7% |
| 1,207 | 4,505 | 2,521 | 44.0% |
| 1,204 | 4,707 | 2,674 | 43.2% |
| 442 | 2,661 | 1,824 | 31.5% |
| 220 | 1,400 | 1,084 | 22.6% |
| 190 | 1,594 | 1,231 | 22.8% |
| 51 | 494 | 491 | 0.6% |

These conversions check correctness and file size. They are separate from
the synthetic throughput measurements. Compact block headers matter most
for the smallest capture: a fixed 72-byte header produced a 540-byte file,
while the selected representation produces 491 bytes.

## See also

- [Guide: Output Formats](../guide/concepts.md#output-formats)
- [Guide: CLI Reference](../guide/cli-reference.md)
- [Profiling Fast](profiling-fast.md)
- [Sampling Python](sampling-python.md)

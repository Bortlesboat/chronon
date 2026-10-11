//! Version 5 sample blocks. Each block starts fresh stream and stack state.
//!
//! Six columns hold the stream dictionary, stream indices, timestamp residuals,
//! status bytes, stack edits, and frame indices. Each column is independently
//! stored raw, as one repeated byte, or as a zstd frame.
//!
//! `encoder` accumulates samples and writes complete blocks. `header` parses
//! and validates all six descriptors before any payload allocation. `columns`
//! owns decompression, scalar cursors, and bit/byte planes. `decoder` applies
//! stack edits and groups repeated samples for the public lending cursors.
//!
//! Blocks reset stream history and both stack caches. Within a block, stack
//! copies can refer only to earlier frame indices. A decode error consumes
//! input and can mutate state; the public cursors must then be discarded.

use chronon_model::NativeThreadId;

use super::types::ProfileProcessId;

mod columns;
mod decoder;
mod encoder;
mod header;

pub(super) use decoder::BlockDecoder;
pub(super) use encoder::BlockEncoder;

const DICTIONARY: usize = 0;
const STREAMS: usize = 1;
const TIMESTAMPS: usize = 2;
const STATUSES: usize = 3;
const EDITS: usize = 4;
const FRAMES: usize = 5;
const COPY_STACK: u32 = u32::MAX;
const MAX_STACK_CACHE_ENTRIES: usize = 256;
const MAX_CACHED_FRAMES: usize = 256 * 1024;
// Bound the sum of each stream's maximum depth within a block. Shrinking a
// stack retains capacity, so its previous peak must still count against this cap.
const MAX_STACK_FRAMES: usize = 2 * 1024 * 1024;
const COLUMN_NAMES: [&str; 6] = [
    "stream dictionary",
    "streams",
    "timestamps",
    "statuses",
    "stack edits",
    "frames",
];
const COLUMN_COUNT: usize = COLUMN_NAMES.len();
// Wire limits bound allocations before reading or decompressing an input block.
const MAX_BLOCK_BYTES: usize = 8 * 1024 * 1024;
const MAX_BLOCK_SAMPLES: u32 = 65_536;
const TARGET_BLOCK_BYTES: usize = 1024 * 1024;
const MAX_REPEAT_RUN_LEN: usize = 4096;

pub(super) enum DecodedRecordKind {
    Single,
    Repeat,
}

struct StreamState {
    thread_id: NativeThreadId,
    process_id: ProfileProcessId,
    timestamp: u64,
    stack: Vec<u32>,
    // Shrinking a stack retains capacity, so its peak still counts toward the budget.
    max_depth: usize,
    // An initial empty stack is different from having seen no stack at all.
    initialized: bool,
}

#[cfg(test)]
mod tests;

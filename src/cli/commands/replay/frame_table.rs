//! Build the per-profile frame table that replay paths share.
//!
//! During live profiling the frame cache naturally shares `Rc<str>` pointers
//! across samples, so the pointer-hash deduplication in collectors like
//! [`FlamegraphCollector`] works out of the box. During replay each call to
//! `FrameInfo::new` would allocate a fresh `Rc<str>`, defeating the dedup and
//! causing O(samples) memory growth instead of O(unique stacks). Building the
//! table once up front and cloning from it (cheap `Rc` refcount bump) keeps
//! all samples that reference the same frame sharing the same pointers.

use std::rc::Rc;

use rustc_hash::FxHashSet;

use chronon_formats::collectors::binary_format::{Error, FrameKind, ProfileReader};
use chronon_unwind::types::{FrameInfo, LocationInfo};

use super::types::{FrameTable, ReplayFrame, ReplayNativeFrame};

pub(super) fn build_frame_table(reader: &ProfileReader) -> Result<FrameTable, Error> {
    let mut strings = FxHashSet::default();
    build_frame_table_with_interner(reader, &mut strings)
}

pub(super) fn build_frame_table_with_interner(
    reader: &ProfileReader,
    interner: &mut FxHashSet<Rc<str>>,
) -> Result<FrameTable, Error> {
    let shared_strings: Vec<_> = reader
        .strings()
        .iter()
        .map(|value| intern_shared_string(interner, value))
        .collect();
    let stats = reader.stats();
    (0..stats.frame_count)
        .map(|i| {
            let stored = reader.get_frame(i).ok_or(Error::InvalidFrameIndex {
                index: i,
                count: stats.frame_count,
            })?;
            let frame = reader.resolve_frame(stored)?;
            let file_name = shared_strings[stored.file_name_idx as usize].clone();
            let func_name = shared_strings[stored.func_name_idx as usize].clone();
            let basename_start = chronon_process::basename_start(&file_name);
            Ok(match frame.kind {
                FrameKind::Python => ReplayFrame::Python(FrameInfo {
                    file_name,
                    location: LocationInfo {
                        lineno: frame.line,
                        end_lineno: frame.end_line.unwrap_or(-1),
                        column: frame.column.unwrap_or(-1),
                        end_column: frame.end_column.unwrap_or(-1),
                    },
                    func_name,
                    opcode: frame.opcode,
                    is_entry: false,
                    basename_start,
                }),
                FrameKind::Native => ReplayFrame::Native(ReplayNativeFrame {
                    func_name,
                    file_or_module: file_name,
                    line: u32::try_from(frame.line).ok(),
                    column: frame.column.and_then(|column| u32::try_from(column).ok()),
                }),
            })
        })
        .collect()
}

fn intern_shared_string(interner: &mut FxHashSet<Rc<str>>, value: &str) -> Rc<str> {
    if let Some(existing) = interner.get(value) {
        return existing.clone();
    }
    let shared: Rc<str> = Rc::from(value);
    interner.insert(shared.clone());
    shared
}

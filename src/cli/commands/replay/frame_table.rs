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

use rustc_hash::FxHashMap;

use chronon_formats::collectors::binary_format::{FrameKind, ProfileReader};
use chronon_unwind::types::{FrameInfo, LocationInfo};

use super::types::{FrameTable, ReplayFrame, ReplayNativeFrame};

pub(super) fn build_frame_table(reader: &ProfileReader) -> FrameTable {
    let mut strings = FxHashMap::default();
    build_frame_table_with_interner(reader, &mut strings)
}

pub(super) fn build_frame_table_with_interner(
    reader: &ProfileReader,
    interner: &mut FxHashMap<String, Rc<str>>,
) -> FrameTable {
    let stats = reader.stats();

    let strings: Vec<Rc<str>> = (0..stats.string_count)
        .map(|i| intern_shared_string(interner, reader.get_string(i).unwrap_or("<?>")))
        .collect();

    let unknown = intern_shared_string(interner, "<?>");

    (0..stats.frame_count)
        .map(|i| {
            let frame = reader
                .get_frame(i)
                .expect("frame index within stats.frame_count");
            let file_name = strings
                .get(frame.file_name_idx as usize)
                .cloned()
                .unwrap_or_else(|| unknown.clone());
            let func_name = strings
                .get(frame.func_name_idx as usize)
                .cloned()
                .unwrap_or_else(|| unknown.clone());
            let basename_start = file_name
                .rfind('/')
                .map_or(0, |i| u16::try_from(i + 1).unwrap_or(0));
            match frame.kind {
                FrameKind::Python => ReplayFrame::Python(FrameInfo {
                    file_name,
                    location: LocationInfo {
                        lineno: frame.position.lineno,
                        end_lineno: frame.position.end_lineno,
                        column: frame.position.column,
                        end_column: frame.position.end_column,
                    },
                    func_name,
                    opcode: frame.position.opcode,
                    is_entry: false,
                    basename_start,
                }),
                FrameKind::Native => ReplayFrame::Native(ReplayNativeFrame {
                    func_name,
                    file_or_module: file_name,
                    line: u32::try_from(frame.position.lineno).ok(),
                    column: u32::try_from(frame.position.column).ok(),
                }),
            }
        })
        .collect()
}

fn intern_shared_string(interner: &mut FxHashMap<String, Rc<str>>, value: &str) -> Rc<str> {
    // Avoid allocating a key String on the hit path; the second lookup on miss
    // is the price for keeping hits zero-alloc without `raw_entry`.
    if let Some(existing) = interner.get(value) {
        return existing.clone();
    }
    let shared: Rc<str> = Rc::from(value);
    interner.insert(value.to_owned(), shared.clone());
    shared
}

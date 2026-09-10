//! Build the per-profile frame table that replay paths share.
//!
//! During live profiling the frame cache naturally shares `Rc<str>` pointers
//! across samples, so the pointer-hash deduplication in collectors like
//! `StackCountCollector` works out of the box. During replay, constructing each
//! `FrameInfo` with fresh strings would allocate new `Rc<str>` values, defeating dedup and
//! causing O(samples) memory growth instead of O(unique stacks). Building the
//! table once up front and cloning from it (cheap `Rc` refcount bump) keeps
//! all samples that reference the same frame sharing the same pointers.

use std::rc::Rc;

use rustc_hash::FxHashSet;

use chronon_formats::collectors::binary_format::{Error, FrameKind, ProfileReader};
use chronon_unwind::{
    FrameInfo, HybridFrame, LocationInfo, NativeFrame, NativeFrameKind, NativeFrameResolution,
    NativeSymbol, SourceLocation,
};

use super::types::FrameTable;

#[derive(Default)]
/// Rebuilds frames while interning strings across all replay sources it sees.
pub(crate) struct FrameTableBuilder {
    strings: FxHashSet<Rc<str>>,
}

impl FrameTableBuilder {
    /// Build the indexed frame table for one profile reader.
    pub(crate) fn build(&mut self, reader: &ProfileReader) -> Result<FrameTable, Error> {
        let shared_strings: Vec<_> = reader
            .strings()
            .iter()
            .map(|value| intern_shared_string(&mut self.strings, value))
            .collect();
        let string_count = u32::try_from(shared_strings.len())
            .map_err(|_| Error::IntegerOverflow("string table length"))?;
        reader
            .frames()
            .iter()
            .map(|frame| {
                let string_at = |index| {
                    shared_strings
                        .get(index as usize)
                        .cloned()
                        .ok_or(Error::InvalidStringIndex {
                            index,
                            count: string_count,
                        })
                };
                let file_name = string_at(frame.file_name_idx)?;
                let func_name = string_at(frame.func_name_idx)?;
                let basename_start = chronon_process::basename_start(&file_name);
                Ok(match frame.kind {
                    FrameKind::Python => HybridFrame::Python(FrameInfo {
                        file_name,
                        location: LocationInfo {
                            lineno: frame.position.lineno,
                            end_lineno: optional_position(frame.position.end_lineno).unwrap_or(-1),
                            column: optional_position(frame.position.column).unwrap_or(-1),
                            end_column: optional_position(frame.position.end_column).unwrap_or(-1),
                        },
                        func_name,
                        opcode: frame.position.opcode,
                        entry_frame: Default::default(),
                        basename_start: u32::try_from(basename_start).unwrap_or(u32::MAX),
                    }),
                    FrameKind::Native | FrameKind::Kernel => HybridFrame::Native(NativeFrame {
                        pc: 0,
                        resolution: NativeFrameResolution::Symbol(
                            NativeSymbol::new(
                                func_name,
                                SourceLocation {
                                    file: Some(file_name.clone()),
                                    line: u32::try_from(frame.position.lineno).ok(),
                                    column: u32::try_from(frame.position.column).ok(),
                                    ..Default::default()
                                },
                                file_name,
                                0,
                            )
                            .into(),
                        ),
                        is_python_runtime: false,
                        kind: if matches!(frame.kind, FrameKind::Kernel) {
                            NativeFrameKind::Kernel
                        } else {
                            NativeFrameKind::Native
                        },
                    }),
                })
            })
            .collect()
    }
}

fn optional_position(value: i32) -> Option<i32> {
    (value >= 0).then_some(value)
}

fn intern_shared_string(interner: &mut FxHashSet<Rc<str>>, value: &str) -> Rc<str> {
    if let Some(existing) = interner.get(value) {
        return existing.clone();
    }
    let shared: Rc<str> = Rc::from(value);
    interner.insert(shared.clone());
    shared
}

//! Shared frame interning for local pprof files and Pyroscope upload windows.
//!
//! Owned strings let completed Pyroscope windows detach from the frame interner.

use std::rc::Rc;
use std::sync::Arc;

use chronon_model::{FrameInfo, FrameList, FrameRef, NativeFrame, NativeSymbol};

use crate::collectors::frame_key::{
    intern_frame as intern_frame_key, FrameKeyRef, FrameKeyTable, StringHashCache,
};
use crate::collectors::{FrameFilters, OpcodeLabels};

use super::units::FrameId;

/// Frame IDs index `frames` until a Pyroscope window remaps them.
pub(in crate::collectors) struct FrameInterner {
    filters: FrameFilters,
    preprocessor: crate::collectors::stacks::FramePreprocessor,
    full_filenames: bool,
    ids: FrameKeyTable,
    string_hashes: StringHashCache,
    pub(in crate::collectors) frames: Vec<ProfileFrame>,
}

impl FrameInterner {
    pub(in crate::collectors) fn new(filters: FrameFilters, full_filenames: bool) -> Self {
        Self {
            filters,
            preprocessor: crate::collectors::stacks::FramePreprocessor::default(),
            full_filenames,
            ids: FrameKeyTable::new(),
            string_hashes: StringHashCache::default(),
            frames: Vec::with_capacity(256),
        }
    }

    /// Apply filters to later stacks, keeping previously interned frames available.
    pub(in crate::collectors) fn set_filters(&mut self, filters: FrameFilters) {
        self.filters = filters;
    }

    /// Set before collection; existing frame metadata retains its original paths.
    pub(in crate::collectors) fn set_full_filenames(&mut self, full_filenames: bool) {
        self.full_filenames = full_filenames;
    }

    fn intern_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        stack: &mut Vec<FrameId>,
    ) -> bool {
        stack.clear();
        for frame in frames {
            if self.preprocessor.skip_frame(self.filters, &frame) {
                continue;
            }
            let id = self.intern_frame(&frame);
            stack.push(id);
        }
        !stack.is_empty()
    }

    /// Expand opcodes and intern filtered frames in leaf-to-root order.
    /// Returns false when no frame remains.
    pub(in crate::collectors) fn intern_stack(
        &mut self,
        frame_list: &FrameList,
        opcode_labels: Option<&OpcodeLabels>,
        stack: &mut Vec<FrameId>,
    ) -> bool {
        match opcode_labels {
            Some(labels) => self.intern_frames(labels.expand_stack(frame_list.iter_all()), stack),
            None => self.intern_frames(frame_list.iter_all(), stack),
        }
    }

    fn intern_frame(&mut self, frame: &FrameRef<'_>) -> FrameId {
        let key = match frame {
            FrameRef::Python(frame) => FrameKeyRef::from_python(frame),
            FrameRef::Native(frame) => FrameKeyRef::from_native_frame(frame),
        };
        let frames = &mut self.frames;
        let full_filenames = self.full_filenames;
        let id = intern_frame_key(&mut self.ids, &mut self.string_hashes, &key, || {
            let id = frames.len() as u32;
            frames.push(ProfileFrame::from_frame(frame, full_filenames));
            id
        });
        FrameId(id)
    }
}

#[derive(Clone)]
/// `line` and `start_line` use zero when source positions are unavailable.
pub(in crate::collectors) struct ProfileFrame {
    pub(in crate::collectors) name: Arc<str>,
    pub(in crate::collectors) file: Arc<str>,
    pub(in crate::collectors) line: i64,
    pub(in crate::collectors) start_line: i64,
}

impl ProfileFrame {
    fn from_frame(frame: &FrameRef<'_>, full_filenames: bool) -> Self {
        match frame {
            FrameRef::Python(frame) => Self::from_python(frame, full_filenames),
            FrameRef::Native(frame) => Self::from_native(frame, full_filenames),
        }
    }

    fn from_python(frame: &FrameInfo, full_filenames: bool) -> Self {
        Self {
            name: arc_from_rc(&frame.func_name),
            file: arc_display_path(&frame.file_name, frame.basename_start(), full_filenames),
            line: frame.location.line().map_or(0, i64::from),
            start_line: 0,
        }
    }

    fn from_native(frame: &NativeFrame, full_filenames: bool) -> Self {
        match frame.symbol() {
            Some(symbol) => Self::from_native_symbol(symbol, full_filenames),
            None => Self {
                name: Arc::from(FrameRef::Native(frame).display_name().as_ref()),
                file: Arc::from(frame.module_name().unwrap_or("")),
                line: 0,
                start_line: 0,
            },
        }
    }

    fn from_native_symbol(symbol: &NativeSymbol, full_filenames: bool) -> Self {
        let (file, basename) = symbol.file().map_or_else(
            || (symbol.module(), symbol.module_basename_start()),
            |file| (file, symbol.file_basename_start()),
        );
        Self {
            name: arc_from_rc(&symbol.name),
            file: arc_display_path(file, basename, full_filenames),
            line: symbol.line().map_or(0, i64::from),
            start_line: symbol.function_start_line().map_or(0, i64::from),
        }
    }
}

fn arc_from_rc(value: &Rc<str>) -> Arc<str> {
    Arc::from(value.as_ref())
}

fn arc_display_path(value: &str, basename: usize, full: bool) -> Arc<str> {
    if full {
        Arc::from(value)
    } else {
        Arc::from(&value[basename..])
    }
}

//! Profile collector that ties all tables together.

use rustc_hash::{FxBuildHasher, FxHashMap};

use crate::output::formatting::extract_basename;
use chronon_unwind::types::frame::FrameInfo;

use super::{
    FrameId, FrameTable, NativeStackId, NativeStackTable, PythonFrameKey, RawSample,
    SampleAccumulator, StackId, StackTable, StoredFrame, StringTable,
};

/// Statistics about the collected profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileStats {
    pub unique_strings: usize,
    pub unique_frames: usize,
    pub unique_python_stacks: usize,
    pub unique_native_stacks: usize,
    pub sample_entries: usize,
    pub total_samples: u64,
}

/// Profile collector for samply-style profiling.
///
/// Combines all tables and provides the main API for:
/// - Recording samples during profiling
/// - Lazy symbolization at the end
/// - Producing collapsed format output
pub struct ProfileCollector {
    /// String interning table.
    pub(crate) strings: StringTable,
    /// Frame interning table.
    pub(crate) frames: FrameTable,
    /// Python stack prefix tree.
    pub(crate) python_stacks: StackTable,
    /// Native PC sequences.
    pub(crate) native_stacks: NativeStackTable,
    /// Sample accumulator.
    pub(crate) samples: SampleAccumulator,
    /// Cache for symbolized PCs (populated during finalization).
    /// Maps PC -> `FrameId` of symbolized frame.
    pub(crate) symbolized_pcs: FxHashMap<u64, FrameId>,
}

impl ProfileCollector {
    /// Create a new profile collector with default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self {
            strings: StringTable::new(),
            frames: FrameTable::new(),
            python_stacks: StackTable::new(),
            native_stacks: NativeStackTable::new(),
            samples: SampleAccumulator::new(),
            symbolized_pcs: FxHashMap::default(),
        }
    }

    /// Intern a Python frame from `FrameInfo`.
    ///
    /// Returns the `FrameId` for this frame.
    #[inline]
    pub fn intern_python_frame(&mut self, frame: &FrameInfo) -> FrameId {
        let file_id = self.strings.intern_rc(&frame.file_name);
        let func_id = self.strings.intern_rc(&frame.func_name);

        let key = PythonFrameKey {
            file_name_id: file_id,
            func_name_id: func_id,
            lineno: frame.location.lineno,
            end_lineno: frame.location.end_lineno,
            column: frame.location.column,
            end_column: frame.location.end_column,
            opcode: frame.opcode,
        };

        self.frames
            .intern_python(key, frame.is_entry, frame.basename_start)
    }

    /// Intern a Python stack (sequence of frames).
    ///
    /// Frames should be in innermost-first order (top of stack first).
    /// Returns the `StackId` of the leaf node.
    #[inline]
    pub fn intern_python_stack(&mut self, frames: &[FrameInfo]) -> StackId {
        if frames.is_empty() {
            return StackId::NONE;
        }

        // Intern frames and build stack in flamegraph order (reverse)
        // frames is innermost-first, we need outermost-first for tree
        let frame_ids: Vec<FrameId> = frames
            .iter()
            .rev() // flamegraph order: outermost first
            .map(|f| self.intern_python_frame(f))
            .collect();

        self.python_stacks.intern_stack_slice(&frame_ids)
    }

    /// Intern a native stack (sequence of PCs).
    ///
    /// PCs should be in innermost-first order.
    /// Returns the `NativeStackId`.
    #[inline]
    pub fn intern_native_stack(&mut self, pcs: &[u64]) -> NativeStackId {
        self.native_stacks.intern(pcs)
    }

    /// Record a sample with both Python and native stacks.
    #[inline]
    pub fn record_sample(
        &mut self,
        thread_id: u64,
        python_stack_id: StackId,
        native_stack_id: NativeStackId,
        status: u8,
    ) {
        self.samples
            .record(thread_id, python_stack_id, native_stack_id, status);
    }

    /// Convenience method to record a sample from raw frames and PCs.
    #[inline]
    pub fn record_sample_raw(
        &mut self,
        thread_id: u64,
        python_frames: &[FrameInfo],
        native_pcs: &[u64],
        status: u8,
    ) {
        let python_stack_id = self.intern_python_stack(python_frames);
        let native_stack_id = self.intern_native_stack(native_pcs);
        self.record_sample(thread_id, python_stack_id, native_stack_id, status);
    }

    /// Get all unique native PCs for batch symbolization.
    #[must_use]
    pub fn all_unique_native_pcs(&self) -> Vec<u64> {
        self.native_stacks.all_unique_pcs()
    }

    /// Register symbolized native frame.
    ///
    /// Call this for each PC after batch symbolization to populate the cache.
    pub fn register_symbolized_pc(
        &mut self,
        pc: u64,
        func_name: &str,
        module: &str,
        file: Option<&str>,
        line: Option<u32>,
    ) {
        let func_id = self.strings.intern(func_name);
        let module_id = self.strings.intern(module);
        let file_id = file.map(|f| self.strings.intern(f));

        let frame_id = self.frames.intern_native_pc(pc);
        self.frames
            .symbolize_frame(frame_id, func_id, module_id, file_id, line);
        self.symbolized_pcs.insert(pc, frame_id);
    }

    /// Get accumulated samples.
    #[must_use]
    pub fn samples(&self) -> &[RawSample] {
        self.samples.samples()
    }

    /// Get Python frames for a sample (no symbolization needed).
    #[must_use]
    pub fn get_sample_python_frames(&self, sample: &RawSample) -> Vec<FrameId> {
        self.python_stacks
            .reconstruct_stack_flamegraph_order(sample.python_stack_id)
    }

    /// Get native PCs for a sample (raw, for user to symbolize).
    #[must_use]
    pub fn get_sample_native_pcs(&self, sample: &RawSample) -> Option<&[u64]> {
        self.native_stacks.get(sample.native_stack_id)
    }

    /// Get statistics about the collection.
    #[must_use]
    pub fn stats(&self) -> ProfileStats {
        ProfileStats {
            unique_strings: self.strings.len(),
            unique_frames: self.frames.len(),
            unique_python_stacks: self.python_stacks.len(),
            unique_native_stacks: self.native_stacks.len(),
            sample_entries: self.samples.len(),
            total_samples: self.samples.total_weight(),
        }
    }

    /// Get the string table.
    #[must_use]
    pub fn strings(&self) -> &StringTable {
        &self.strings
    }

    /// Get the frame table.
    #[must_use]
    pub fn frames(&self) -> &FrameTable {
        &self.frames
    }

    /// Get the Python stack table.
    #[must_use]
    pub fn python_stacks(&self) -> &StackTable {
        &self.python_stacks
    }

    /// Get the native stack table.
    #[must_use]
    pub fn native_stacks(&self) -> &NativeStackTable {
        &self.native_stacks
    }
}

impl Default for ProfileCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// Finalized profile ready for output.
pub struct FinalizedProfile {
    pub strings: StringTable,
    pub frames: FrameTable,
    pub python_stacks: StackTable,
    pub native_stacks: NativeStackTable,
    pub samples: Vec<RawSample>,
    pub symbolized_pcs: FxHashMap<u64, FrameId>,
}

impl FinalizedProfile {
    /// Create from a `ProfileCollector`.
    #[must_use]
    pub fn from_collector(collector: ProfileCollector) -> Self {
        Self {
            strings: collector.strings,
            frames: collector.frames,
            python_stacks: collector.python_stacks,
            native_stacks: collector.native_stacks,
            samples: collector.samples.finalize(),
            symbolized_pcs: collector.symbolized_pcs,
        }
    }

    /// Generate collapsed format counts.
    ///
    /// Returns a map from collapsed stack string to sample count.
    #[must_use]
    pub fn generate_collapsed_counts(&self) -> FxHashMap<String, u64> {
        let mut counts = FxHashMap::with_capacity_and_hasher(self.samples.len(), FxBuildHasher);

        for sample in &self.samples {
            let collapsed = self.format_sample_collapsed(sample);
            if !collapsed.is_empty() {
                *counts.entry(collapsed).or_insert(0) += sample.weight;
            }
        }

        counts
    }

    /// Format a single sample as a collapsed stack string (Python frames only).
    fn format_sample_collapsed(&self, sample: &RawSample) -> String {
        let python_frames = self
            .python_stacks
            .reconstruct_stack_flamegraph_order(sample.python_stack_id);

        if python_frames.is_empty() {
            return String::new();
        }

        let mut buf = String::with_capacity(python_frames.len() * 64);

        for (i, frame_id) in python_frames.iter().enumerate() {
            if i > 0 {
                buf.push(';');
            }
            self.format_frame_collapsed(*frame_id, &mut buf);
        }

        buf
    }

    /// Format a single frame as collapsed string.
    fn format_frame_collapsed(&self, frame_id: FrameId, buf: &mut String) {
        let Some(frame) = self.frames.get(frame_id) else {
            buf.push_str("<unknown>");
            return;
        };

        match frame {
            StoredFrame::Python {
                file_name_id,
                func_name_id,
                lineno,
                ..
            } => {
                let func_name = self.strings.get(*func_name_id).unwrap_or("<unknown>");
                let file_name = self.strings.get(*file_name_id).unwrap_or("<unknown>");
                let basename = extract_basename(file_name);

                // Check for synthetic frames (file == "~")
                if file_name == "~" {
                    buf.push_str(func_name);
                } else {
                    buf.push_str(func_name);
                    buf.push_str(" (");
                    buf.push_str(basename);
                    buf.push(':');
                    buf.push_str(itoa::Buffer::new().format(*lineno));
                    buf.push(')');
                }
            }
            StoredFrame::NativeUnsymbolized { pc } => {
                use std::fmt::Write;
                let _ = write!(buf, "<0x{pc:x}>");
            }
            StoredFrame::NativeSymbolized {
                func_name_id,
                module_id,
                line,
                ..
            } => {
                let func_name = self.strings.get(*func_name_id).unwrap_or("<unknown>");
                let module = self.strings.get(*module_id).unwrap_or("<unknown>");
                let modname = extract_basename(module);

                buf.push_str(func_name);
                buf.push_str(" [");
                buf.push_str(modname);
                if let Some(l) = line {
                    buf.push(':');
                    buf.push_str(itoa::Buffer::new().format(*l));
                }
                buf.push(']');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_unwind::types::frame::LocationInfo;

    fn make_frame(func: &str, file: &str, line: i32) -> FrameInfo {
        FrameInfo::new(
            file.to_string(),
            LocationInfo {
                lineno: line,
                end_lineno: line,
                column: 0,
                end_column: 0,
            },
            func.to_string(),
            None,
            false,
        )
    }

    #[test]
    fn test_record_sample() {
        let mut collector = ProfileCollector::new();

        let frames = vec![
            make_frame("inner", "/path/to/file.py", 10),
            make_frame("outer", "/path/to/file.py", 20),
        ];

        collector.record_sample_raw(1, &frames, &[], 0);
        collector.record_sample_raw(1, &frames, &[], 0); // same stack - should merge

        assert_eq!(collector.samples.len(), 1);
        assert_eq!(collector.samples.total_weight(), 2);
    }

    #[test]
    fn test_generate_collapsed() {
        let mut collector = ProfileCollector::new();

        let frames = vec![
            make_frame("inner", "/path/to/file.py", 10),
            make_frame("outer", "/path/to/file.py", 20),
        ];

        collector.record_sample_raw(1, &frames, &[], 0);

        let finalized = FinalizedProfile::from_collector(collector);
        let counts = finalized.generate_collapsed_counts();

        assert_eq!(counts.len(), 1);

        // Check the collapsed format
        let (stack, count) = counts.iter().next().unwrap();
        assert_eq!(*count, 1);
        assert!(stack.contains("outer"));
        assert!(stack.contains("inner"));
        assert!(stack.contains("file.py"));
    }

    #[test]
    fn test_stats() {
        let mut collector = ProfileCollector::new();

        let frames1 = vec![make_frame("func1", "/file1.py", 10)];
        let frames2 = vec![make_frame("func2", "/file2.py", 20)];

        collector.record_sample_raw(1, &frames1, &[], 0);
        collector.record_sample_raw(1, &frames2, &[], 0);
        collector.record_sample_raw(1, &frames1, &[], 0); // back to frames1

        let stats = collector.stats();
        let expected = ProfileStats {
            unique_strings: 4, // func1, func2, /file1.py, /file2.py
            unique_frames: 2,
            unique_python_stacks: 2,
            unique_native_stacks: 0,
            sample_entries: 3, // 3 non-consecutive samples
            total_samples: 3,
        };
        assert_eq!(stats, expected);
    }
}

//! Stack-collapse collector - produces the classic folded/collapsed stack format.
//!
//! Output is one line per unique stack, with semicolon-separated frames
//! followed by a space and the sample count:
//!
//! ```text
//! func_a (a.py:1);func_b (b.py:2) 42
//! func_c (c.py:3) 7
//! ```
//!
//! This is the standard input format for Brendan Gregg's FlameGraph tools
//! and many other profiling visualization tools.

use std::fs::File;
use std::io::{self, BufWriter, Write};

use chronon_unwind::types::FrameList;

use super::stacks::{FrameFilters, PointerHashedCounts};
use super::{Collector, OpcodeLabels};

/// Collector that writes collapsed/folded stack traces as plain text.
pub struct StackCollapseCollector {
    stack_counts: PointerHashedCounts,
    sample_count: u64,
    filters: FrameFilters,
    opcode_labels: Option<OpcodeLabels>,
}

impl Default for StackCollapseCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl StackCollapseCollector {
    /// Create a new stack-collapse collector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            stack_counts: PointerHashedCounts::new(),
            sample_count: 0,
            filters: FrameFilters::default(),
            opcode_labels: None,
        }
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filters.python_runtime = filter;
        self
    }

    /// Drop importlib bootstrap frames from collected stacks.
    #[must_use]
    pub fn with_hide_importlib(mut self, hide: bool) -> Self {
        self.filters.importlib = hide;
        self
    }

    /// Enable opcode frame expansion.
    #[must_use]
    pub fn with_opcode_names(mut self, labels: OpcodeLabels) -> Self {
        self.opcode_labels = Some(labels);
        self
    }

    /// Show full file paths instead of basenames.
    #[must_use]
    pub fn with_full_filenames(mut self, full_filenames: bool) -> Self {
        self.stack_counts.set_full_filenames(full_filenames);
        self
    }
}

impl StackCollapseCollector {
    fn write_collapsed(&self, output: &str) -> io::Result<()> {
        if self.stack_counts.is_empty() {
            return Ok(());
        }

        let counts = self.stack_counts.to_collapsed_counts();

        let mut lines: Vec<(&str, u64)> = counts
            .iter()
            .map(|(stack, &count)| (stack.as_str(), count))
            .collect();
        lines.sort_unstable_by_key(|(stack, _)| *stack);

        let file = File::create(output)?;
        let mut writer = BufWriter::new(file);
        let mut itoa_buf = itoa::Buffer::new();

        for (stack, count) in lines {
            writer.write_all(stack.as_bytes())?;
            writer.write_all(b" ")?;
            writer.write_all(itoa_buf.format(count).as_bytes())?;
            writer.write_all(b"\n")?;
        }

        writer.flush()
    }
}

impl Collector for StackCollapseCollector {
    fn collect(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::python::stack::ThreadStatus,
    ) -> io::Result<()> {
        if self.stack_counts.record_frame_list(
            frame_list,
            self.filters,
            self.opcode_labels.as_ref(),
        ) {
            self.sample_count += 1;
        }
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        self.write_collapsed(output)
    }

    fn finish(mut self: Box<Self>, output: &str) -> io::Result<()> {
        self.snapshot(output)
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

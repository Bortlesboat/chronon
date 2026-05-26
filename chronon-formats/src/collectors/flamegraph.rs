//! Flamegraph collector - aggregates stacks for flamegraph SVG output.

use crate::output::write_flamegraph_svg;
use chronon_unwind::types::FrameList;

use super::stacks::{FrameFilters, PointerHashedCounts};
use super::{Collector, OpcodeLabels};

/// Flamegraph collector - aggregates identical stacks and writes SVG output.
pub struct FlamegraphCollector {
    stack_counts: PointerHashedCounts,
    sample_count: u64,
    pid: i32,
    filters: FrameFilters,
    opcode_labels: Option<OpcodeLabels>,
}

impl FlamegraphCollector {
    /// Create a new flamegraph collector.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            stack_counts: PointerHashedCounts::new(),
            sample_count: 0,
            pid,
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

impl Collector for FlamegraphCollector {
    fn collect(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::python::stack::ThreadStatus,
    ) -> std::io::Result<()> {
        if self.stack_counts.record_frame_list(
            frame_list,
            self.filters,
            self.opcode_labels.as_ref(),
        ) {
            self.sample_count += 1;
        }
        Ok(())
    }

    fn snapshot(&mut self, output: &str) -> std::io::Result<()> {
        if self.stack_counts.is_empty() {
            return Ok(());
        }
        let counts = self.stack_counts.to_collapsed_counts();
        write_flamegraph_svg(&counts, output, self.pid, self.sample_count)
    }

    fn finish(mut self: Box<Self>, output: &str) -> std::io::Result<()> {
        self.snapshot(output)
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

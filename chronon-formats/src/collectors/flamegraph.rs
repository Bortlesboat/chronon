//! Flamegraph collector - aggregates stacks for flamegraph SVG output.

use std::rc::Rc;

use crate::output::write_flamegraph_svg;

use super::stacks::{FrameFilters, StackCounts};
use super::{Collector, OpcodeLabels};

/// Flamegraph collector - aggregates identical stacks and writes SVG output.
pub struct FlamegraphCollector {
    stack_counts: StackCounts,
    sample_count: u64,
    pid: i32,
    filters: FrameFilters,
    opcode_labels: Option<Rc<OpcodeLabels>>,
}

impl FlamegraphCollector {
    /// Create a new flamegraph collector.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            stack_counts: StackCounts::new(),
            sample_count: 0,
            pid,
            filters: FrameFilters::default(),
            opcode_labels: None,
        }
    }

    super::frame_filter_builders!(opcodes);

    /// Show full file paths instead of basenames.
    #[must_use]
    pub fn with_full_filenames(mut self, full_filenames: bool) -> Self {
        self.stack_counts.set_full_filenames(full_filenames);
        self
    }
}

impl Collector for FlamegraphCollector {
    super::stack_count_collector!();

    fn snapshot(&mut self, output: &str) -> std::io::Result<()> {
        if self.stack_counts.is_empty() {
            return Ok(());
        }
        let counts = self.stack_counts.to_collapsed_counts();
        write_flamegraph_svg(&counts, output, self.pid, self.sample_count)
    }
}

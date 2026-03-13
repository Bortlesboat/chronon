//! Flamegraph collector - aggregates stacks for flamegraph SVG output.

use crate::output::write_flamegraph_svg;
use chronon_unwind::types::FrameList;

use super::stacks::PointerHashedCounts;
use super::Collector;

/// Flamegraph collector - aggregates identical stacks and writes SVG output.
pub struct FlamegraphCollector {
    stack_counts: PointerHashedCounts,
    sample_count: u64,
    pid: i32,
    filter_python_runtime: bool,
}

impl FlamegraphCollector {
    /// Create a new flamegraph collector.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            stack_counts: PointerHashedCounts::new(),
            sample_count: 0,
            pid,
            filter_python_runtime: false,
        }
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }
}

impl Collector for FlamegraphCollector {
    fn collect(
        &mut self,
        _thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::python::stack::ThreadStatus,
    ) -> std::io::Result<()> {
        self.stack_counts
            .record_frame_list(frame_list, self.filter_python_runtime);
        self.sample_count += 1;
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

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

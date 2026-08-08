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

use std::io::{self, Write};
use std::rc::Rc;

use super::stacks::{FrameFilters, StackCounts};
use super::{Collector, OpcodeLabels};
use std::path::Path;

use super::utils::write_atomic;

/// Buffer size for the atomic collapsed-stack write.
const IO_BUF_CAPACITY: usize = 256 * 1024;

/// Collector that writes collapsed/folded stack traces as plain text.
pub struct StackCollapseCollector {
    stack_counts: StackCounts,
    filters: FrameFilters,
    opcode_labels: Option<Rc<OpcodeLabels>>,
}

impl StackCollapseCollector {
    /// Create a new stack-collapse collector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            stack_counts: StackCounts::new(),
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

super::prepared_replay::impl_count_replay_strategy!(StackCollapseCollector);

impl Default for StackCollapseCollector {
    fn default() -> Self {
        Self::new()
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

        write_atomic(
            Path::new(output),
            "collapse.tmp",
            IO_BUF_CAPACITY,
            |writer| {
                let mut itoa_buf = itoa::Buffer::new();
                for (stack, count) in lines {
                    writer.write_all(stack.as_bytes())?;
                    writer.write_all(b" ")?;
                    writer.write_all(itoa_buf.format(count).as_bytes())?;
                    writer.write_all(b"\n")?;
                }
                Ok(())
            },
        )
    }
}

impl Collector for StackCollapseCollector {
    super::stack_count_collector!();

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        self.write_collapsed(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::{PreparedReplay, PreparedSampleBatch, ReplaySampleInfo};
    use chronon_unwind::{FrameInfo, FrameList, LocationInfo, ThreadStatus};

    fn frame_list() -> FrameList {
        FrameList::owned(vec![FrameInfo {
            file_name: "worker.py".into(),
            location: LocationInfo {
                lineno: 12,
                end_lineno: 12,
                column: 0,
                end_column: 0,
            },
            func_name: "work".into(),
            opcode: None,
            is_entry: false,
            basename_start: 0,
        }])
    }

    #[test]
    fn prepared_replay_matches_normal_collection() {
        let temp = tempfile::tempdir().unwrap();
        let normal_path = temp.path().join("normal.collapsed");
        let prepared_path = temp.path().join("prepared.collapsed");
        let frames = frame_list();
        let samples = [
            ReplaySampleInfo {
                timestamp_us: 10,
                status: ThreadStatus::UNKNOWN,
            },
            ReplaySampleInfo {
                timestamp_us: 20,
                status: ThreadStatus::UNKNOWN,
            },
        ];

        let mut normal = StackCollapseCollector::new();
        for sample in samples {
            normal
                .collect(1, 2, sample.timestamp_us, &frames, sample.status)
                .unwrap();
        }
        Box::new(normal)
            .finish(normal_path.to_str().unwrap())
            .unwrap();

        let mut prepared = PreparedReplay::from(StackCollapseCollector::new());
        let stack = prepared.prepare_stack(&frames).unwrap().unwrap();
        let mut prepared_samples = PreparedSampleBatch::with_capacity(samples.len());
        for sample in samples {
            let sample = prepared
                .prepare_sample(1, 2, sample.timestamp_us, sample.status)
                .unwrap()
                .unwrap();
            prepared_samples.push(sample).unwrap();
        }
        prepared
            .collect_stack(stack, &mut prepared_samples)
            .unwrap();
        prepared.finish(prepared_path.to_str().unwrap()).unwrap();

        assert_eq!(
            std::fs::read(normal_path).unwrap(),
            std::fs::read(prepared_path).unwrap()
        );
    }
}

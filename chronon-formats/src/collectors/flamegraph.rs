//! Flamegraph collector - aggregates stacks for flamegraph SVG output.

use std::rc::Rc;

use crate::output::write_flamegraph_svg;

use super::capture::CaptureMetadata;
use super::stacks::{FrameFilters, StackCounts};
use super::{Collector, OpcodeLabels};

/// Flamegraph collector - aggregates identical stacks and writes SVG output.
pub struct FlamegraphCollector {
    stack_counts: StackCounts,
    pid: i32,
    filters: FrameFilters,
    opcode_labels: Option<Rc<OpcodeLabels>>,
    subtitle: Option<String>,
}

impl FlamegraphCollector {
    /// Create a new flamegraph collector.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            stack_counts: StackCounts::new(),
            pid,
            filters: FrameFilters::default(),
            opcode_labels: None,
            subtitle: None,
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

fn flamegraph_subtitle(metadata: &CaptureMetadata) -> Option<String> {
    let process = metadata.processes.first()?;
    let mut parts = Vec::new();
    match (&process.user, &process.host) {
        (Some(user), Some(host)) => parts.push(format!("{user}@{host}")),
        (Some(user), None) => parts.push(user.clone()),
        (None, Some(host)) => parts.push(host.clone()),
        (None, None) => {}
    }
    if let Some(command_line) = &process.command_line {
        parts.push(command_line.clone());
    }
    (!parts.is_empty()).then(|| parts.join("  "))
}

super::prepared_replay::impl_count_replay_strategy!(FlamegraphCollector);

impl Collector for FlamegraphCollector {
    super::stack_count_collector!();

    fn snapshot(&mut self, output: &str) -> std::io::Result<()> {
        if self.stack_counts.is_empty() {
            return Ok(());
        }
        let counts = self.stack_counts.to_collapsed_counts();
        write_flamegraph_svg(
            &counts,
            output,
            self.pid,
            self.stack_counts.sample_count(),
            self.subtitle.as_deref(),
        )
    }

    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.subtitle = flamegraph_subtitle(metadata);
    }
}

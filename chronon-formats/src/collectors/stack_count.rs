//! Aggregated stacks rendered as flamegraph SVG or folded/collapsed text.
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

use super::prepared_replay::ReplayStrategy;
use super::stacks::{FrameFilters, StackCountHandle, StackCounts};
#[cfg(feature = "flamegraph")]
use super::CaptureMetadata;
use super::{Collector, OpcodeLabels, PreparedStackId, ReplaySampleInfo, SampleRun};
use chronon_process::{FrameList, ThreadStatus};
use std::path::Path;

use super::output_fs::write_atomic;

/// Buffer size for the atomic collapsed-stack write.
const IO_BUF_CAPACITY: usize = 256 * 1024;

enum StackCountOutput {
    Collapsed,
    #[cfg(feature = "flamegraph")]
    Flamegraph {
        pid: i32,
        subtitle: Option<String>,
    },
}

/// Aggregates identical stacks for collapsed text or flamegraph SVG output.
pub struct StackCountCollector {
    output: String,
    stack_counts: StackCounts,
    filters: FrameFilters,
    opcode_labels: Option<OpcodeLabels>,
    format: StackCountOutput,
}

impl StackCountCollector {
    /// Create a new stack-collapse collector.
    #[must_use]
    pub fn collapsed(output: &str) -> Self {
        Self {
            output: output.to_owned(),
            stack_counts: StackCounts::new(),
            filters: FrameFilters::default(),
            opcode_labels: None,
            format: StackCountOutput::Collapsed,
        }
    }

    #[cfg(feature = "flamegraph")]
    #[must_use]
    /// Create a collector for an SVG flamegraph titled with `pid`.
    pub fn flamegraph(output: &str, pid: i32) -> Self {
        Self {
            format: StackCountOutput::Flamegraph {
                pid,
                subtitle: None,
            },
            ..Self::collapsed(output)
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

impl StackCountCollector {
    fn write_output(&self, output: &str) -> io::Result<()> {
        match &self.format {
            StackCountOutput::Collapsed => self.write_collapsed(output),
            #[cfg(feature = "flamegraph")]
            StackCountOutput::Flamegraph { pid, subtitle } => {
                if self.stack_counts.is_empty() {
                    return Ok(());
                }
                let counts = self.stack_counts.to_collapsed_counts();
                crate::output::write_flamegraph_svg(
                    &counts,
                    output,
                    *pid,
                    self.stack_counts.sample_count(),
                    subtitle.as_deref(),
                )
            }
        }
    }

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

impl Collector for StackCountCollector {
    fn collect(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: ThreadStatus,
    ) -> io::Result<()> {
        self.stack_counts
            .record_frame_list(frame_list, self.filters, self.opcode_labels.as_ref());
        Ok(())
    }

    fn collect_run(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> io::Result<()> {
        self.stack_counts.record_frame_list_count(
            frame_list,
            self.filters,
            self.opcode_labels.as_ref(),
            run.count,
        );
        Ok(())
    }

    fn finish(self: Box<Self>) -> io::Result<()> {
        self.write_output(&self.output)
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.opcode_labels = opcode_labels;
    }

    fn replay_collect_prepared(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        frame_list: &FrameList,
        samples: &[ReplaySampleInfo],
    ) -> io::Result<()> {
        self.stack_counts.record_frame_list_count(
            frame_list,
            self.filters,
            self.opcode_labels.as_ref(),
            samples.len() as u64,
        );
        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.stack_counts.sample_count()
    }

    fn snapshot(&mut self, output: &str) -> io::Result<()> {
        self.write_output(output)
    }

    #[cfg(feature = "flamegraph")]
    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        if let StackCountOutput::Flamegraph { subtitle, .. } = &mut self.format {
            *subtitle = flamegraph_subtitle(metadata);
        }
    }
}

impl ReplayStrategy for StackCountCollector {
    type State = ();
    type Stack = StackCountHandle;
    type Error = io::Error;

    fn prepare_stack(
        &mut self,
        _state: &mut Self::State,
        frame_list: &FrameList,
    ) -> io::Result<Option<Self::Stack>> {
        Ok(self.stack_counts.prepare_frame_list(
            frame_list,
            self.filters,
            self.opcode_labels.as_ref(),
        ))
    }

    fn collect_stack(
        &mut self,
        _state: &mut Self::State,
        _process_id: i32,
        _thread_id: u64,
        _stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &[ReplaySampleInfo],
    ) -> io::Result<()> {
        self.stack_counts
            .record_prepared_count(*stack, samples.len() as u64);
        Ok(())
    }
}

#[cfg(feature = "flamegraph")]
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

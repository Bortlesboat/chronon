//! Sample collectors plus shared binary-format support.

mod binary;
mod capture;
mod capture_env;
#[cfg(feature = "chrometrace")]
mod chrometrace;
#[cfg(test)]
mod cross_module_tests;
#[cfg(feature = "flamegraph")]
mod flamegraph;
mod frame_intern;
mod frame_key;
mod gecko;
mod json;
mod multiplex;
mod opcode_labels;
pub(crate) mod output_fs;
mod prepared_replay;
#[cfg(feature = "pyroscope")]
pub mod pyroscope;
mod speedscope;
mod spool;
mod stackcollapse;
mod stacks;
mod thread_key;

pub use binary::BinaryCollector;
pub use capture::{capture_metadata_for_process, CaptureMetadata, ProcessCaptureInfo};
pub use capture_env::current_host;
#[cfg(feature = "chrometrace")]
pub use chrometrace::ChrometraceCollector;
#[cfg(feature = "flamegraph")]
pub use flamegraph::FlamegraphCollector;
pub use gecko::{GeckoCollector, GeckoOptions};
pub use multiplex::MultiplexCollector;
pub use opcode_labels::{OpcodeLabels, OpcodeNameTable};
pub use output_fs::sidecar_path;
pub use prepared_replay::{
    PreparedReplay, PreparedReplayError, PreparedSample, PreparedSampleBatch,
    PreparedSampleBatchPushError, PreparedStackId,
};
pub use speedscope::SpeedscopeCollector;
pub use stackcollapse::StackCollapseCollector;
pub use stacks::{is_importlib_frame, FrameFilters};

const SYSCALL_FRAME_PREFIX: &str = "syscall: ";
const MAX_SYSCALL_LABEL_BYTES: usize = 1024;

#[must_use]
pub fn blocked_syscall_frame(description: &str) -> chronon_process::FrameInfo {
    let mut label = format!("{SYSCALL_FRAME_PREFIX}{description}");
    if label.len() > MAX_SYSCALL_LABEL_BYTES {
        let end = label.floor_char_boundary(MAX_SYSCALL_LABEL_BYTES - '…'.len_utf8());
        label.truncate(end);
        label.push('…');
    }
    chronon_process::FrameInfo::synthetic(&label)
}

#[cfg(feature = "chrometrace")]
fn is_blocked_syscall_frame(name: &str, file: Option<&str>) -> bool {
    file == Some(chronon_process::SYNTHETIC_FILENAME) && name.starts_with(SYSCALL_FRAME_PREFIX)
}

macro_rules! frame_filter_builders {
    () => {
        /// Drop native frames marked as Python runtime internals.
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
    };
    (opcodes) => {
        $crate::collectors::frame_filter_builders!();

        /// Enable opcode frame expansion.
        #[must_use]
        pub fn with_opcode_names(mut self, labels: OpcodeLabels) -> Self {
            self.opcode_labels = Some(std::rc::Rc::new(labels));
            self
        }
    };
}
pub(crate) use frame_filter_builders;

/// The `Collector` half shared by the collectors that aggregate identical stacks
/// into counts. They share the four fields these methods touch and override only
/// `snapshot` themselves.
macro_rules! stack_count_collector {
    () => {
        fn collect(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            _timestamp_us: u64,
            frame_list: &chronon_process::FrameList,
            _status: chronon_process::ThreadStatus,
        ) -> std::io::Result<()> {
            self.stack_counts.record_frame_list(
                frame_list,
                self.filters,
                self.opcode_labels.as_deref(),
            );
            Ok(())
        }

        fn collect_run(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            run: $crate::collectors::SampleRun,
            frame_list: &chronon_process::FrameList,
        ) -> std::io::Result<()> {
            self.stack_counts.record_frame_list_count(
                frame_list,
                self.filters,
                self.opcode_labels.as_deref(),
                run.count,
            );
            Ok(())
        }

        fn finish(mut self: Box<Self>, output: &str) -> std::io::Result<()> {
            self.snapshot(output)
        }

        fn set_opcode_labels(&mut self, opcode_labels: Option<$crate::collectors::OpcodeLabels>) {
            self.opcode_labels = opcode_labels.map(std::rc::Rc::new);
        }

        fn replay_collect_prepared(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            frame_list: &chronon_process::FrameList,
            samples: &[$crate::collectors::ReplaySampleInfo],
        ) -> std::io::Result<()> {
            let count = samples.len() as u64;
            self.stack_counts.record_frame_list_count(
                frame_list,
                self.filters,
                self.opcode_labels.as_deref(),
                count,
            );
            Ok(())
        }

        fn sample_count(&self) -> u64 {
            self.stack_counts.sample_count()
        }
    };
}
pub(crate) use stack_count_collector;

use chronon_process::{FrameList, ThreadStatus};
use std::num::NonZeroU64;

const DEFAULT_SAMPLE_INTERVAL_US: u64 = 1_000;
pub type SampleInterval = Option<NonZeroU64>;

fn effective_sample_interval_us(interval: SampleInterval) -> u64 {
    interval.map_or(DEFAULT_SAMPLE_INTERVAL_US, NonZeroU64::get)
}

/// Replay metadata for one logical sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplaySampleInfo {
    pub timestamp_us: u64,
    pub status: ThreadStatus,
}

/// A contiguous run of logical samples that share one stack and status.
#[derive(Clone, Copy)]
pub struct SampleRun {
    pub first_timestamp_us: u64,
    pub last_timestamp_us: u64,
    pub count: u64,
    pub status: ThreadStatus,
}

impl SampleRun {
    fn timestamp_at(self, index: u64) -> u64 {
        let span = self
            .last_timestamp_us
            .saturating_sub(self.first_timestamp_us);
        let steps = self.count.saturating_sub(1).max(1);
        let offset = (u128::from(span) * u128::from(index) / u128::from(steps)) as u64;
        self.first_timestamp_us.saturating_add(offset)
    }
}

/// Trait for collecting profiling samples and producing output files.
///
/// Each collector implements `collect()` directly. Collectors that support
/// `--opcodes` use [`OpcodeLabels`] to inline synthetic opcode frames.
///
/// Large structured outputs should preserve bounded-memory writing semantics.
/// In particular, the JSON collectors that can grow with sample count should
/// not assemble the complete output file in memory before writing it. Gecko
/// and Speedscope keep sample history on disk and serialize from spool files
/// during snapshot/finalize, while Chrometrace streams packets to a temporary
/// sidecar as they are observed and renames it onto the destination at finish.
///
/// Collectors that write a local file must leave the destination path holding
/// only a complete file: a failed or dropped run must leave the previous file
/// (or nothing) rather than a partial output at the destination name. The
/// shared `output_fs::write_atomic` helper and `output_fs::TemporaryFileGuard` provide
/// the temp-then-rename machinery every local-file collector uses.
pub trait Collector {
    /// Process a single profiling sample.
    ///
    /// # Errors
    /// Returns an I/O error if writing sample data fails.
    fn collect(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) -> std::io::Result<()>;

    /// Process a contiguous run of samples that share one stack and status.
    fn collect_run(
        &mut self,
        process_id: i32,
        thread_id: u64,
        run: SampleRun,
        frame_list: &FrameList,
    ) -> std::io::Result<()> {
        for index in 0..run.count {
            self.collect(
                process_id,
                thread_id,
                run.timestamp_at(index),
                frame_list,
                run.status,
            )?;
        }
        Ok(())
    }

    /// Write a point-in-time snapshot of the profile collected so far.
    ///
    /// The collector remains usable after this call — new samples can
    /// continue to be collected and subsequent snapshots will include them.
    ///
    /// # Errors
    /// Returns an I/O error if writing the output fails.
    fn snapshot(&mut self, output: &str) -> std::io::Result<()>;

    fn supports_snapshot(&self) -> bool {
        true
    }

    /// Finalize and write output, consuming the collector.
    ///
    /// Streaming collectors (e.g. binary, chrometrace) bind their destination
    /// at construction and ignore `output` here. Non-streaming collectors write
    /// to `output`.
    ///
    /// # Errors
    /// Returns an I/O error if writing the output fails.
    fn finish(self: Box<Self>, output: &str) -> std::io::Result<()>;

    /// Attach self-describing capture metadata (host, user, command line,
    /// per-process labels) to the profile.
    ///
    /// Called once after construction by both live capture and replay/merge.
    /// Formats that can persist or display it override this; the rest ignore it.
    fn set_capture_metadata(&mut self, _metadata: &capture::CaptureMetadata) {}

    /// Update opcode labels used to expand synthetic opcode frames.
    ///
    /// Merged replay can switch tables between spools when subprocesses come
    /// from different Python minor versions.
    fn set_opcode_labels(&mut self, _opcode_labels: Option<OpcodeLabels>) {}

    /// Replay hook invoked before frames are materialized.
    ///
    /// Return `Ok(true)` when the replay caller should still rebuild the
    /// stack frames for this sample, or `Ok(false)` when the collector has
    /// fully handled the metadata-only path and does not need frames.
    fn replay_prepare_sample(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        _timestamp_us: u64,
        _status: ThreadStatus,
    ) -> std::io::Result<bool> {
        Ok(true)
    }

    /// Replay hook for one or more samples that share the same stack.
    ///
    /// The default path replays them one by one through [`Self::collect`]. Replay
    /// implementations can override this to reuse work across repeated-stack
    /// runs after calling [`Self::replay_prepare_sample`] for each logical sample.
    /// The replay driver may split a large repeated-stack run into multiple
    /// bounded batches, so implementations must not assume they receive the
    /// full run in one callback.
    fn replay_collect_prepared(
        &mut self,
        process_id: i32,
        thread_id: u64,
        frame_list: &FrameList,
        samples: &[ReplaySampleInfo],
    ) -> std::io::Result<()> {
        for sample in samples {
            self.collect(
                process_id,
                thread_id,
                sample.timestamp_us,
                frame_list,
                sample.status,
            )?;
        }
        Ok(())
    }

    /// Get current sample count.
    fn sample_count(&self) -> u64;
}

pub mod binary_format;

#[cfg(test)]
mod tests {
    #[cfg(feature = "chrometrace")]
    use super::{blocked_syscall_frame, is_blocked_syscall_frame};
    use super::{effective_sample_interval_us, DEFAULT_SAMPLE_INTERVAL_US};

    #[test]
    fn unspecified_sample_interval_uses_rendering_default() {
        assert_eq!(
            effective_sample_interval_us(None),
            DEFAULT_SAMPLE_INTERVAL_US
        );
        assert_eq!(
            effective_sample_interval_us(std::num::NonZeroU64::new(250)),
            250
        );
    }

    #[cfg(feature = "chrometrace")]
    #[test]
    fn blocked_syscall_frame_is_synthetic_and_bounded() {
        // GIVEN
        let description = "é".repeat(1024);
        let description_bytes =
            super::MAX_SYSCALL_LABEL_BYTES - super::SYSCALL_FRAME_PREFIX.len() - '…'.len_utf8();

        // WHEN
        let frame = blocked_syscall_frame(&description);
        let expected = format!(
            "{}{}…",
            super::SYSCALL_FRAME_PREFIX,
            "é".repeat(description_bytes / 'é'.len_utf8())
        );

        // THEN
        assert_eq!(frame.func_name.as_ref(), expected.as_str());
        assert_eq!(
            frame.file_name.as_ref(),
            chronon_process::SYNTHETIC_FILENAME
        );
        assert!(is_blocked_syscall_frame(
            &frame.func_name,
            Some(frame.file_name.as_ref())
        ));
    }
}

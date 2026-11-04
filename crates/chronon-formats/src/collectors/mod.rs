//! Sample collectors plus shared binary-format support.

mod binary;
mod capture;
mod capture_env;
#[cfg(feature = "chrometrace")]
mod chrometrace;
#[cfg(test)]
mod cross_module_tests;
mod frame_intern;
mod frame_key;
mod gecko;
mod json;
mod multiplex;
mod opcode_labels;
pub(crate) mod output_fs;
#[cfg(feature = "pprof")]
mod pprof;
mod pprof_kind;
pub use pprof_kind::PprofProfileKind;
mod prepared_replay;
#[cfg(feature = "pyroscope")]
pub mod pyroscope;
mod speedscope;
mod spool;
mod stack_count;
mod stacks;
mod thread_key;

pub use binary::BinaryCollector;
pub use capture::{CaptureMetadata, ProcessCaptureInfo};
pub use capture_env::current_host;
#[cfg(feature = "chrometrace")]
pub use chrometrace::ChrometraceCollector;
pub use gecko::{GeckoCollector, GeckoOptions};
pub use multiplex::MultiplexCollector;
pub use opcode_labels::{OpcodeLabels, OpcodeNameTable};
pub use output_fs::sidecar_path;
#[cfg(feature = "pprof")]
pub use pprof::PprofCollector;
pub use prepared_replay::{PreparedReplay, PreparedReplayError, PreparedSample, PreparedStackId};
pub use speedscope::SpeedscopeCollector;
pub use stack_count::StackCountCollector;
pub use stacks::{is_importlib_frame, FrameFilters};

const SYSCALL_FRAME_PREFIX: &str = "syscall: ";
const MAX_SYSCALL_LABEL_BYTES: usize = 1024;

/// Build the synthetic leaf frame used for a thread blocked in a system call.
///
/// The UTF-8 label is limited to 1,024 bytes, including the prefix and the
/// ellipsis used for a truncated description.
#[must_use]
pub fn blocked_syscall_frame(description: &str) -> chronon_model::FrameInfo {
    let mut label = format!("{SYSCALL_FRAME_PREFIX}{description}");
    if label.len() > MAX_SYSCALL_LABEL_BYTES {
        let end = label.floor_char_boundary(MAX_SYSCALL_LABEL_BYTES - '…'.len_utf8());
        label.truncate(end);
        label.push('…');
    }
    chronon_model::FrameInfo::synthetic(&label)
}

#[cfg(feature = "chrometrace")]
fn is_blocked_syscall_frame(name: &str, file: Option<&str>) -> bool {
    file == Some(chronon_model::SYNTHETIC_FILENAME) && name.starts_with(SYSCALL_FRAME_PREFIX)
}

macro_rules! frame_filter_builders {
    () => {
        /// Set the frame filters applied before this collector stores a stack.
        #[must_use]
        pub fn with_filters(mut self, filters: FrameFilters) -> Self {
            self.filters = filters;
            self
        }
    };
    (opcodes) => {
        $crate::collectors::frame_filter_builders!();

        /// Set the Python opcode table used to add synthetic opcode frames.
        #[must_use]
        pub fn with_opcode_labels(mut self, labels: Option<OpcodeLabels>) -> Self {
            self.opcode_labels = labels;
            self
        }
    };
}
pub(crate) use frame_filter_builders;

use chronon_model::{FrameList, ThreadStatus};
use std::num::NonZeroU64;

const DEFAULT_SAMPLE_INTERVAL_US: u64 = 1_000;
/// An optional sampling interval in microseconds.
///
/// Formats that need an interval use 1,000 microseconds when this is `None`.
pub type SampleInterval = Option<NonZeroU64>;

fn effective_sample_interval_us(interval: SampleInterval) -> u64 {
    interval.map_or(DEFAULT_SAMPLE_INTERVAL_US, NonZeroU64::get)
}

/// Apply `operation` to every child and return the first error.
///
/// Multiplexed outputs are independent, so one failing child must not stop
/// the rest from receiving the same call.
fn visit_all<T, E>(
    children: impl IntoIterator<Item = T>,
    mut operation: impl FnMut(T) -> Result<(), E>,
) -> Result<(), E> {
    let mut first_error = None;
    for child in children {
        if let Err(error) = operation(child) {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Replay metadata for one logical sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReplaySampleInfo {
    pub(crate) timestamp_us: u64,
    pub(crate) status: ThreadStatus,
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
    /// Set the measured mean interval for duration-based output, in nanoseconds.
    /// Install a finite positive value before the first sample; later calls update it.
    fn set_sample_interval_ns(&mut self, _interval_ns: f64) {}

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
    /// The collector remains usable after this call. New samples can
    /// continue to be collected and subsequent snapshots will include them.
    ///
    /// # Errors
    /// Returns an I/O error if writing the output fails.
    fn snapshot(&mut self, output: &str) -> std::io::Result<()>;

    /// Return whether [`Self::snapshot`] is supported by this collector.
    ///
    /// Multiplex collectors use this to skip children that cannot write a
    /// snapshot. The default is `true`.
    fn supports_snapshot(&self) -> bool {
        true
    }

    /// Finalize and write output, consuming the collector.
    ///
    /// The destination is bound at construction.
    ///
    /// # Errors
    /// Returns an I/O error if writing the output fails.
    fn finish(self: Box<Self>) -> std::io::Result<()>;

    /// Attach self-describing capture metadata (host, user, command line,
    /// per-process labels) to the profile.
    ///
    /// Called once after construction by both live capture and replay/merge.
    /// The default applies recorded timing; formats can also retain the metadata.
    fn set_capture_metadata(&mut self, metadata: &capture::CaptureMetadata) {
        if let Some(interval) = metadata.sample_interval_ns() {
            self.set_sample_interval_ns(interval);
        }
    }

    /// Record a live thread's latest OS name, retaining its PID/TID identity.
    fn set_thread_name(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        _name: &str,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// Attribute later `collect` and `collect_run` calls to an OpenTelemetry span.
    ///
    /// Live capture calls this when the span changes between samples.
    /// Formats that cannot record spans ignore it.
    fn set_trace_context(&mut self, _context: Option<chronon_model::TraceContext>) {}

    /// Update opcode labels used to expand synthetic opcode frames.
    ///
    /// Merged replay can switch tables between spools when subprocesses come
    /// from different Python minor versions.
    fn set_opcode_labels(&mut self, _opcode_labels: Option<OpcodeLabels>) {}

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
        assert_eq!(frame.file_name.as_ref(), chronon_model::SYNTHETIC_FILENAME);
        assert!(is_blocked_syscall_frame(
            &frame.func_name,
            Some(frame.file_name.as_ref())
        ));
    }
}

//! Sample collectors plus shared binary-format support.

mod binary;
mod chrometrace;
mod flamegraph;
pub mod gecko;
pub mod opcode_labels;
mod speedscope;
mod stackcollapse;
pub(crate) mod stacks;
pub mod utils;

pub use binary::BinaryCollector;
pub use chrometrace::ChrometraceCollector;
pub use flamegraph::FlamegraphCollector;
pub use gecko::{GeckoCollector, GeckoOptions};
pub use opcode_labels::{OpcodeLabels, OpcodeNameTable};
pub use speedscope::SpeedscopeCollector;
pub use stackcollapse::StackCollapseCollector;

use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::FrameList;

/// Trait for collecting profiling samples and producing output files.
///
/// Each collector implements `collect()` directly.  Collectors that support
/// `--opcodes` use `OpcodeLabels::expand_stack()` / `expand_flamegraph()`
/// iterator adapters to inline synthetic opcode frames with zero allocation.
pub trait Collector {
    /// Process a single profiling sample.
    ///
    /// # Errors
    /// Returns an I/O error if writing sample data fails.
    fn collect(
        &mut self,
        thread_id: u64,
        timestamp_us: u64,
        frame_list: &FrameList,
        status: ThreadStatus,
    ) -> std::io::Result<()>;

    /// Write a point-in-time snapshot of the profile collected so far.
    ///
    /// The collector remains usable after this call — new samples can
    /// continue to be collected and subsequent snapshots will include them.
    ///
    /// # Errors
    /// Returns an I/O error if writing the output fails.
    fn snapshot(&mut self, output: &str) -> std::io::Result<()>;

    /// Finalize and write output, consuming the collector.
    ///
    /// # Errors
    /// Returns an I/O error if writing the output fails.
    fn finish(self: Box<Self>, output: &str) -> std::io::Result<()>;

    /// Get current sample count.
    fn sample_count(&self) -> u64;
}

pub mod binary_format;

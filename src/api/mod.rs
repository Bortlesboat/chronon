//! Public API for low-allocation stack sampling.
//!
//! This module provides a simple, ergonomic API for sampling live Python
//! processes, optionally with native C/C++/Rust frames.
//! The unwinder reuses its caches and scratch buffers across repeated samples.

mod error;
mod recorder;
mod types;

use std::rc::Rc;

pub use error::{Error, Result, SampleFailureKind};
pub use recorder::Recorder;
pub use types::{Frame, StackTrace, Thread, ThreadStatus};

use error::{map_attach_error, map_sample_error};

use crate::{
    HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder, ProfilingMode,
    PythonUnwinder, ThreadSelection, UnwinderConfig,
};

/// Builder for configuring a `Sampler`.
#[derive(Debug, Clone, Copy)]
pub struct SamplerBuilder {
    config: UnwinderConfig,
}

impl Default for SamplerBuilder {
    fn default() -> Self {
        let mut config = UnwinderConfig::default();
        config.python.cache_frames = true;
        Self { config }
    }
}

impl SamplerBuilder {
    #[inline]
    fn thread_selection(self) -> ThreadSelection {
        self.config.profiling.mode.into()
    }

    fn unwinder_config(self) -> UnwinderConfig {
        self.config
    }

    /// Enable native (C/C++/Rust) stack unwinding.
    #[must_use]
    pub fn native(mut self) -> Self {
        self.config.native.enabled = true;
        self
    }

    /// Include pure native threads when native unwinding is enabled.
    ///
    /// This extends sampling to threads created outside Python that never
    /// registered a Python thread state, such as `std::thread` workers parked
    /// in Rust or C/C++ code.
    #[must_use]
    pub fn include_native_threads(mut self) -> Self {
        self.config.native.include_native_threads = true;
        self
    }

    /// Set sampling mode.
    #[must_use]
    pub fn mode(mut self, mode: ProfilingMode) -> Self {
        self.config.profiling.mode = mode;
        self.config.profiling.skip_non_matching_threads =
            !matches!(mode, ProfilingMode::Wall | ProfilingMode::All);
        self
    }

    /// Disable frame caching.
    #[must_use]
    pub fn no_cache(mut self) -> Self {
        self.config.python.cache_frames = false;
        self
    }

    /// Enable blocking mode: suspend all threads during each sample.
    ///
    /// This prevents "torn stacks" - inconsistent stack traces caused by threads
    /// moving while being sampled. Python stores call stacks as linked lists
    /// (`f_back` pointers), and reading requires multiple syscalls. Without
    /// suspension, the program continues executing between reads, causing data
    /// races that corrupt frame pointers mid-read.
    ///
    /// # Platform Behavior
    ///
    /// - **macOS**: Uses `task_suspend()` for atomic all-thread suspension
    /// - **Linux**: Uses batched ptrace SEIZE+INTERRUPT for all threads
    ///
    /// # Performance
    ///
    /// Blocking mode adds ~100μs overhead per sample on Linux, ~10μs on macOS.
    /// The target process is completely paused during sampling.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use chronon::Sampler;
    ///
    /// let pid = 1234;
    /// let mut sampler = Sampler::builder()
    ///     .blocking()  // Enable blocking mode
    ///     .attach(pid)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn blocking(mut self) -> Self {
        self.config.profiling.blocking = true;
        self
    }

    /// Enable bytecode opcode collection.
    ///
    /// When enabled, the sampler captures the bytecode opcode being executed
    /// at each sample point. This enables instruction-level profiling.
    ///
    /// The API exposes raw opcode numbers. CLI output can resolve names for
    /// supported CPython versions using hardcoded per-version tables.
    #[must_use]
    pub fn opcodes(mut self) -> Self {
        self.config.python.opcodes = true;
        self
    }

    /// Return whether native stack unwinding is enabled.
    #[must_use]
    pub fn native_enabled(&self) -> bool {
        self.config.native.enabled
    }

    /// Return whether blocking sampling is enabled.
    #[must_use]
    pub fn blocking_enabled(&self) -> bool {
        self.config.profiling.blocking
    }

    /// Return whether bytecode opcode collection is enabled.
    #[must_use]
    pub fn opcodes_enabled(&self) -> bool {
        self.config.python.opcodes
    }

    /// Return the configured sampling mode.
    #[must_use]
    pub fn sampling_mode(&self) -> ProfilingMode {
        self.config.profiling.mode
    }

    /// Attach to a process.
    ///
    /// # Errors
    ///
    /// Returns an error if attachment fails or the configuration is invalid.
    pub fn attach(self, pid: i32) -> Result<Sampler> {
        Sampler::attach_with_config(pid, self)
    }
}

enum SamplerUnwinder {
    Python(Box<InitializedPythonUnwinder>),
    Hybrid(Box<InitializedHybridUnwinder>),
}

impl SamplerUnwinder {
    fn get_stack_trace(
        &mut self,
    ) -> std::result::Result<Vec<crate::InterpreterResult>, chronon_unwind::Error> {
        match self {
            Self::Python(unwinder) => unwinder.get_stack_trace(),
            Self::Hybrid(unwinder) => unwinder.get_stack_trace(),
        }
    }

    fn for_each_thread_sample<F>(
        &mut self,
        callback: F,
    ) -> std::result::Result<(), chronon_unwind::Error>
    where
        F: FnMut(crate::ThreadSample<'_>) -> chronon_unwind::Result<()>,
    {
        match self {
            Self::Python(unwinder) => unwinder.for_each_thread_sample(callback),
            Self::Hybrid(unwinder) => unwinder.for_each_thread_sample(callback),
        }
    }

    fn python_version(&self) -> (u32, u32, u32) {
        let offsets = match self {
            Self::Python(unwinder) => unwinder.debug_offsets(),
            Self::Hybrid(unwinder) => unwinder.debug_offsets(),
        };

        (
            offsets.major_version(),
            offsets.minor_version(),
            offsets.micro_version(),
        )
    }
}

/// Main entry point for stack sampling.
///
/// Owns the unwinder state and the most recent public stack trace.
pub struct Sampler {
    pid: i32,
    /// Internal unwinder selected from the builder's native mode.
    unwinder: SamplerUnwinder,
    /// Pre-allocated result buffer.
    result: StackTrace,
}

impl Sampler {
    /// Attach to a process with default settings.
    ///
    /// Defaults: cache enabled, all threads, Python-only stacks.
    ///
    /// # Errors
    ///
    /// Returns an error if attachment fails.
    pub fn attach(pid: i32) -> Result<Self> {
        Self::attach_with_config(pid, SamplerBuilder::default())
    }

    /// Create a builder for custom configuration.
    #[must_use]
    pub fn builder() -> SamplerBuilder {
        SamplerBuilder::default()
    }

    /// Attach with custom configuration.
    fn attach_with_config(pid: i32, config: SamplerBuilder) -> Result<Self> {
        let unwinder_config = config.unwinder_config();
        let thread_selection = config.thread_selection();

        let unwinder = if unwinder_config.native.enabled {
            let unwinder = HybridUnwinder::attach_with_config(pid, unwinder_config)
                .map_err(map_attach_error)?;
            SamplerUnwinder::Hybrid(Box::new(
                unwinder.init(thread_selection).map_err(Error::from)?,
            ))
        } else {
            let unwinder =
                PythonUnwinder::with_config(pid, unwinder_config).map_err(map_attach_error)?;
            SamplerUnwinder::Python(Box::new(
                unwinder.init(thread_selection).map_err(Error::from)?,
            ))
        };

        Ok(Self {
            pid,
            unwinder,
            result: StackTrace::new(),
        })
    }

    /// Sample all threads once.
    ///
    /// Returns a reference to the internal buffer - valid until next `sample()`.
    ///
    /// # Errors
    ///
    /// Returns an error if the sampling operation fails.
    #[inline]
    pub fn sample(&mut self) -> Result<&StackTrace> {
        self.result.clear();
        let results = self.unwinder.get_stack_trace().map_err(map_sample_error)?;

        for interp in &results {
            for thread_info in &interp.threads {
                self.result
                    .push_thread(Self::convert_thread_info(thread_info));
            }
        }

        Ok(&self.result)
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns (major, minor, micro) version tuple.
    #[inline]
    pub fn python_version(&self) -> (u32, u32, u32) {
        self.unwinder.python_version()
    }

    /// Convert internal `ThreadInfo` to public Thread.
    #[inline]
    fn convert_thread_info(info: &crate::python::stack::threads::ThreadInfo) -> Thread {
        let mut frames = Vec::with_capacity(info.stack.len());

        for frame_ref in info.stack.iter_all() {
            let frame = match frame_ref {
                crate::FrameRef::Python(pf) => Frame::Python {
                    function: pf.func_name.clone(),
                    file: pf.file_name.clone(),
                    line: pf.location.lineno,
                    end_line: pf.location.end_lineno,
                    column: pf.location.column,
                    end_column: pf.location.end_column,
                    opcode: pf.opcode,
                },
                crate::FrameRef::Native(nf) => {
                    let native_ref = crate::FrameRef::Native(nf);
                    Frame::Native {
                        function: nf.symbol.as_ref().map_or_else(
                            || native_ref.display_name().into_owned().into(),
                            |symbol| Rc::clone(&symbol.name),
                        ),
                        module: nf.symbol.as_ref().map_or_else(
                            || native_ref.module_or_unknown().into(),
                            |symbol| Rc::clone(&symbol.module),
                        ),
                        line: nf
                            .symbol
                            .as_ref()
                            .and_then(|symbol| symbol.line)
                            .and_then(|line| i32::try_from(line).ok()),
                    }
                }
            };
            frames.push(frame);
        }

        Thread {
            id: info.thread_id.as_u64(),
            status: info.status.into(),
            frames,
        }
    }
}

/// Sample a process once with default settings.
///
/// # Errors
///
/// Returns an error if attachment or sampling fails.
pub fn sample(pid: i32) -> Result<StackTrace> {
    sample_with(pid, std::convert::identity)
}

/// Sample a process once with custom settings.
///
/// # Errors
///
/// Returns an error if attachment or sampling fails.
pub fn sample_with<F>(pid: i32, configure: F) -> Result<StackTrace>
where
    F: FnOnce(SamplerBuilder) -> SamplerBuilder,
{
    let mut sampler = configure(Sampler::builder()).attach(pid)?;
    let trace = sampler.sample()?;
    Ok(trace.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_builder_defaults_to_python_only_config() {
        let config = SamplerBuilder::default().unwinder_config();

        assert!(!config.native.enabled);
        assert!(config.python.cache_frames);
        assert!(!config.profiling.skip_non_matching_threads);
    }

    #[test]
    fn sampler_builder_native_and_cpu_mode_map_into_unwinder_config() {
        let config = SamplerBuilder::default()
            .native()
            .include_native_threads()
            .mode(ProfilingMode::Cpu)
            .opcodes()
            .no_cache()
            .unwinder_config();

        assert!(config.native.enabled);
        assert!(config.native.include_native_threads);
        assert!(config.profiling.skip_non_matching_threads);
        assert_eq!(config.profiling.mode, ProfilingMode::Cpu);
        assert!(config.python.opcodes);
        assert!(!config.python.cache_frames);
    }

    #[test]
    fn sampler_builder_mode_round_trips_and_keeps_every_thread_for_wall_and_all() {
        for mode in [
            ProfilingMode::Wall,
            ProfilingMode::Cpu,
            ProfilingMode::Gil,
            ProfilingMode::All,
            ProfilingMode::Exception,
        ] {
            let builder = SamplerBuilder::default().mode(mode);
            assert_eq!(builder.sampling_mode(), mode, "{mode:?} must round-trip");

            let config = builder.unwinder_config();
            assert_eq!(config.profiling.mode, mode);
            // Wall and All both keep every thread; the difference between them is
            // the scheduler read, not the selection.
            let keeps_every_thread = matches!(mode, ProfilingMode::Wall | ProfilingMode::All);
            assert_eq!(
                config.profiling.skip_non_matching_threads, !keeps_every_thread,
                "{mode:?} thread selection"
            );
        }
    }

    #[test]
    fn test_thread_status_display() {
        let status = ThreadStatus::from_bits(ThreadStatus::ON_CPU | ThreadStatus::HAS_GIL);
        assert_eq!(format!("{status}"), "[GIL, CPU]");

        let status = ThreadStatus::from_bits(ThreadStatus::ON_CPU);
        assert_eq!(format!("{status}"), "[CPU]");

        let status = ThreadStatus::from_bits(0);
        assert_eq!(format!("{status}"), "[IDLE]");
    }

    #[test]
    fn test_frame_display() {
        let frame = Frame::Python {
            function: "foo".into(),
            file: "/path/to/test.py".into(),
            line: 42,
            end_line: 42,
            column: 0,
            end_column: 10,
            opcode: None,
        };
        assert_eq!(format!("{frame}"), "foo (test.py:42)");

        let frame = Frame::Native {
            function: "malloc".into(),
            module: "/lib/libc.so.6".into(),
            line: None,
        };
        assert_eq!(format!("{frame}"), "malloc [libc.so.6]");
    }

    #[test]
    fn test_map_attach_error_preserves_permission_denied() {
        let err = chronon_unwind::Error::permission_denied("ptrace denied");
        match map_attach_error(err) {
            Error::PermissionDenied { source } => {
                assert!(source.to_string().contains("ptrace denied"));
            }
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[test]
    fn test_map_attach_error_keeps_not_python_detail_on_attach() {
        let err = chronon_unwind::Error::NotPython(
            "Failed to find PyRuntime section in process 1234".to_string(),
        );
        match map_attach_error(err) {
            Error::Attach { source } => {
                let message = source.to_string();
                assert!(message.contains("Not a Python process"));
                assert!(message.contains("Failed to find PyRuntime section"));
            }
            other => panic!("expected Attach, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_preserves_permission_denied() {
        let err = chronon_unwind::Error::permission_denied("ptrace denied");
        match map_sample_error(err) {
            Error::PermissionDenied { source } => {
                assert!(source.to_string().contains("ptrace denied"));
            }
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_non_permission_stays_sample() {
        let err = chronon_unwind::Error::InvalidData("something broke".to_string());
        let mapped = map_sample_error(err);
        assert!(mapped.sample_failure_kind().is_none());
        match mapped {
            Error::Sample { source } => {
                assert!(source.to_string().contains("something broke"));
            }
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_preserves_merge_alignment_kind() {
        let err = chronon_unwind::Error::native_python_merge_alignment_failed(
            chronon_process::MergeAlignmentCause::TooFewPythonFrames {
                python_groups: 1,
                eval_frames: 2,
            },
        );
        let mapped = map_sample_error(err);
        assert_eq!(
            mapped.sample_failure_kind(),
            Some(SampleFailureKind::NativePythonMergeAlignment)
        );
        match mapped {
            Error::Sample { source } => {
                let message = source.to_string();
                assert!(message.contains("Native/Python stack merge alignment failed"));
                assert!(matches!(
                    source,
                    chronon_unwind::Error::NativePythonMergeAlignmentFailed {
                        source: chronon_process::MergeAlignmentCause::TooFewPythonFrames {
                            python_groups: 1,
                            eval_frames: 2,
                        }
                    }
                ));
            }
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    #[test]
    fn test_not_python_display_uses_user_facing_message() {
        let rendered = format!("{}", Error::NotPython);
        assert!(rendered.contains("not a Python interpreter"));
    }

    #[test]
    fn test_permission_denied_display_includes_guidance() {
        let rendered = format!(
            "{}",
            Error::PermissionDenied {
                source: chronon_unwind::Error::permission_denied(
                    "ptrace seize failed: Operation not permitted",
                ),
            }
        );
        assert!(rendered.contains("permission denied"));
        assert!(rendered.contains("ptrace seize failed"));
    }
}

//! Public API for low-allocation stack sampling.
//!
//! This module provides a simple, ergonomic API for sampling live Python
//! processes, optionally with native C/C++/Rust frames.
//! After warmup, repeated `sample()` calls reuse internal buffers and avoid
//! repeated allocations.

mod error;
mod types;

pub use error::{Error, Result, SampleFailureKind};
pub use types::{Frame, SamplingMode, StackTrace, Thread, ThreadStatus};

use error::{map_attach_error, map_sample_error};

use crate::{
    HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder, PythonUnwinder,
    UnwinderConfig,
};

/// Profiling feature toggles for a `SamplerBuilder`.
///
/// Groups the boolean profiling options (native unwinding, blocking mode,
/// opcode collection) into a single sub-struct to keep `SamplerBuilder` flat.
#[derive(Debug, Clone, Copy, Default)]
pub struct SamplerFeatures {
    /// Enable native (C/C++/Rust) stack unwinding.
    pub native: bool,
    /// Include pure native threads when native unwinding is enabled.
    pub include_native_threads: bool,
    /// Enable blocking mode: suspend all threads during sampling.
    pub blocking: bool,
    /// Enable bytecode opcode collection.
    pub opcodes: bool,
}

/// Builder for configuring a `Sampler`.
#[derive(Debug, Clone, Copy)]
pub struct SamplerBuilder {
    features: SamplerFeatures,
    mode: SamplingMode,
    cache: bool,
}

impl Default for SamplerBuilder {
    fn default() -> Self {
        Self {
            features: SamplerFeatures::default(),
            mode: SamplingMode::All,
            cache: true, // Cache enabled by default
        }
    }
}

impl SamplerBuilder {
    #[inline]
    fn thread_selection(self) -> crate::ThreadSelection {
        self.mode.thread_selection()
    }

    fn unwinder_config(self) -> UnwinderConfig {
        use crate::{DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig};

        let should_filter = !matches!(self.mode, SamplingMode::All);

        UnwinderConfig {
            profiling: ProfilingConfig {
                mode: self.mode.into(),
                blocking: self.features.blocking,
                skip_non_matching_threads: should_filter,
                ..Default::default()
            },
            native: NativeUnwindConfig {
                enabled: self.features.native,
                include_native_threads: self.features.include_native_threads,
                ..Default::default()
            },
            python: PythonUnwindConfig {
                cache_frames: self.cache,
                opcodes: self.features.opcodes,
                ..Default::default()
            },
            debug: DebugConfig::default(),
        }
    }

    /// Enable native (C/C++/Rust) stack unwinding.
    #[must_use]
    pub fn native(mut self) -> Self {
        self.features.native = true;
        self
    }

    /// Include pure native threads when native unwinding is enabled.
    ///
    /// This extends sampling to threads created outside Python that never
    /// registered a Python thread state, such as `std::thread` workers parked
    /// in Rust or C/C++ code.
    #[must_use]
    pub fn include_native_threads(mut self) -> Self {
        self.features.include_native_threads = true;
        self
    }

    /// Set sampling mode.
    #[must_use]
    pub fn mode(mut self, mode: SamplingMode) -> Self {
        self.mode = mode;
        self
    }

    /// Disable frame caching.
    #[must_use]
    pub fn no_cache(mut self) -> Self {
        self.cache = false;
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
        self.features.blocking = true;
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
        self.features.opcodes = true;
        self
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
    Python(InitializedPythonUnwinder),
    Hybrid(InitializedHybridUnwinder),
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

    fn python_version(&self) -> (u8, u8, u8) {
        let offsets = match self {
            Self::Python(unwinder) => unwinder.debug_offsets(),
            Self::Hybrid(unwinder) => unwinder.debug_offsets(),
        };

        (
            offsets.major_version() as u8,
            offsets.minor_version() as u8,
            offsets.micro_version() as u8,
        )
    }
}

/// Main entry point for stack sampling.
///
/// Owns all buffers and reuses them across samples for zero allocation.
pub struct Sampler {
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
        // --native and --blocking are mutually exclusive
        if config.features.native && config.features.blocking {
            return Err(Error::Attach(
                "--native and --blocking cannot be used together. \
                 Native mode already includes thread suspension."
                    .to_string(),
            ));
        }

        let unwinder_config = config.unwinder_config();
        let thread_selection = config.thread_selection();

        let unwinder = if unwinder_config.native_enabled() {
            let unwinder = HybridUnwinder::attach_with_config(pid, unwinder_config)
                .map_err(map_attach_error)?;
            SamplerUnwinder::Hybrid(unwinder.init(thread_selection).map_err(Error::from)?)
        } else {
            let unwinder =
                PythonUnwinder::with_config(pid, unwinder_config).map_err(map_attach_error)?;
            SamplerUnwinder::Python(unwinder.init(thread_selection).map_err(Error::from)?)
        };

        Ok(Self {
            unwinder,
            result: StackTrace::new(),
        })
    }

    fn fill_stack_trace(&mut self, out: &mut StackTrace) -> Result<()> {
        out.clear();
        let results = self.unwinder.get_stack_trace().map_err(map_sample_error)?;

        for interp in &results {
            for thread_info in &interp.threads {
                out.push_thread(Self::convert_thread_info(thread_info));
            }
        }

        Ok(())
    }

    /// Sample all threads once.
    ///
    /// Returns a reference to the internal buffer - valid until next `sample()`.
    /// **Zero allocation** after warmup.
    ///
    /// # Errors
    ///
    /// Returns an error if the sampling operation fails.
    #[inline]
    pub fn sample(&mut self) -> Result<&StackTrace> {
        let mut result = std::mem::take(&mut self.result);
        let fill_result = self.fill_stack_trace(&mut result);
        self.result = result;
        fill_result?;
        Ok(&self.result)
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns (major, minor, micro) version tuple.
    #[inline]
    pub fn python_version(&self) -> (u8, u8, u8) {
        self.unwinder.python_version()
    }

    /// Sample into user-provided buffer.
    ///
    /// # Errors
    ///
    /// Returns an error if the sampling operation fails.
    #[inline]
    pub fn sample_into(&mut self, out: &mut StackTrace) -> Result<()> {
        self.fill_stack_trace(out)
    }

    /// Convert internal `ThreadInfo` to public Thread.
    #[inline]
    fn convert_thread_info(info: &crate::python::stack::threads::ThreadInfo) -> Thread {
        let mut frames = Vec::with_capacity(info.stack.len());

        for stack_frame_ref in &info.stack {
            let frame = match stack_frame_ref {
                crate::stack::StackFrameRef::Hybrid(sf) => match sf {
                    crate::stack::StackFrame::Python(pf) => Frame::Python {
                        function: pf.func_name.clone(),
                        file: pf.file_name.clone(),
                        line: pf.location.lineno,
                        end_line: pf.location.end_lineno,
                        column: pf.location.column,
                        end_column: pf.location.end_column,
                        opcode: pf.opcode,
                    },
                    crate::stack::StackFrame::Native(nf) => Frame::Native {
                        function: nf.func_name.clone(),
                        module: nf.module.clone(),
                        // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                        line: nf.line.map(|l| l as i32),
                    },
                },
                crate::stack::StackFrameRef::Python(pf) => Frame::Python {
                    function: pf.func_name.clone(),
                    file: pf.file_name.clone(),
                    line: pf.location.lineno,
                    end_line: pf.location.end_lineno,
                    column: pf.location.column,
                    end_column: pf.location.end_column,
                    opcode: pf.opcode,
                },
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
    use crate::ProfilingMode;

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
            .mode(SamplingMode::CpuOnly)
            .opcodes()
            .no_cache()
            .unwinder_config();

        assert!(config.native.enabled);
        assert!(config.profiling.skip_non_matching_threads);
        assert_eq!(config.profiling.mode, ProfilingMode::Cpu);
        assert!(config.python.opcodes);
        assert!(!config.python.cache_frames);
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
        let err = chronon_unwind::Error::PermissionDenied("ptrace denied".to_string());
        match map_attach_error(err) {
            Error::PermissionDenied(msg) => assert!(msg.contains("ptrace denied")),
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[test]
    fn test_map_attach_error_keeps_not_python_detail_on_attach() {
        let err = chronon_unwind::Error::NotPython(
            "Failed to find PyRuntime section in process 1234".to_string(),
        );
        match map_attach_error(err) {
            Error::Attach(message) => {
                assert!(message.contains("Not a Python process"));
                assert!(message.contains("Failed to find PyRuntime section"));
            }
            other => panic!("expected Attach, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_preserves_permission_denied() {
        let err = chronon_unwind::Error::PermissionDenied("ptrace denied".to_string());
        match map_sample_error(err) {
            Error::PermissionDenied(msg) => assert!(msg.contains("ptrace denied")),
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_non_permission_stays_sample() {
        let err = chronon_unwind::Error::RuntimeError("something broke".to_string());
        match map_sample_error(err) {
            Error::Sample { message, kind } => {
                assert!(message.contains("something broke"));
                assert!(kind.is_none());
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
        match map_sample_error(err) {
            Error::Sample { message, kind } => {
                assert!(message.contains("Native/Python stack merge alignment failed"));
                assert!(message
                    .contains("caused by: Too few Python frame groups (1) for eval frames (2)"));
                assert_eq!(kind, Some(SampleFailureKind::NativePythonMergeAlignment));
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
            Error::PermissionDenied("ptrace seize failed: Operation not permitted".to_string())
        );
        assert!(rendered.contains("permission denied"));
        assert!(rendered.contains("ptrace seize failed"));
    }
}

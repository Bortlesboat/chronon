//! Public API for low-allocation stack sampling.
//!
//! This module provides a simple, ergonomic API for sampling live Python
//! processes, optionally with native C/C++/Rust frames.
//! The unwinder reuses its caches and scratch buffers across repeated samples.

mod error;
mod types;

use std::rc::Rc;

pub use error::Error;
pub use types::{Frame, StackTrace, Thread};

use error::{map_attach_error, map_sample_error, Result};

use crate::{
    HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder, ProfilingMode,
    PythonUnwinder, UnwinderConfig,
};

/// Builder for configuring a `Sampler`.
pub struct SamplerBuilder {
    config: UnwinderConfig,
}

impl Default for SamplerBuilder {
    fn default() -> Self {
        let mut config = UnwinderConfig::default();
        config.python.frame_cache = Some(crate::FrameCacheConfig::default());
        Self { config }
    }
}

impl SamplerBuilder {
    /// Enable native (C/C++/Rust) stack unwinding.
    #[must_use]
    pub fn native(mut self) -> Self {
        self.config.native.enabled = true;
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
    /// use chronon::SamplerBuilder;
    ///
    /// let pid = 1234;
    /// let mut sampler = SamplerBuilder::default()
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
    /// Internal unwinder selected from the builder's native mode.
    unwinder: SamplerUnwinder,
    /// Pre-allocated result buffer.
    result: StackTrace,
}

impl Sampler {
    /// Attach with custom configuration.
    fn attach_with_config(pid: i32, config: SamplerBuilder) -> Result<Self> {
        let unwinder_config = config.config;
        let thread_selection = unwinder_config.profiling.mode.into();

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
            unwinder,
            result: StackTrace::default(),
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
    fn convert_thread_info(info: &chronon_unwind::ThreadInfo) -> Thread {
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
                            |symbol| Rc::clone(symbol.module_rc()),
                        ),
                        line: nf
                            .symbol
                            .as_ref()
                            .and_then(|symbol| symbol.line())
                            .and_then(|line| i32::try_from(line).ok()),
                    }
                }
            };
            frames.push(frame);
        }

        Thread {
            id: info.thread_id.as_u64(),
            status: info.status,
            frames,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_builder_defaults_to_python_only_config() {
        let config = SamplerBuilder::default().config;

        assert!(!config.native.enabled);
        assert!(config.python.frame_cache.is_some());
        assert!(!config.profiling.skip_non_matching_threads);
    }

    #[test]
    fn sampler_builder_native_and_cpu_mode_map_into_unwinder_config() {
        let config = SamplerBuilder::default()
            .native()
            .mode(ProfilingMode::Cpu)
            .blocking()
            .opcodes()
            .config;

        assert!(config.native.enabled);
        assert!(config.profiling.skip_non_matching_threads);
        assert_eq!(config.profiling.mode, ProfilingMode::Cpu);
        assert!(config.profiling.blocking);
        assert!(config.python.opcodes);
        assert!(config.python.frame_cache.is_some());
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
            let config = builder.config;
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
    fn test_map_attach_error_preserves_permission_denied() {
        let err = chronon_process::Error::permission_denied("ptrace denied").into();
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
        let err = chronon_process::Error::permission_denied("ptrace denied").into();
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
        match mapped {
            Error::Sample { source } => {
                assert!(source.to_string().contains("something broke"));
            }
            other => panic!("expected Sample, got {other:?}"),
        }
    }

    #[test]
    fn test_map_sample_error_preserves_merge_alignment_cause() {
        let err = chronon_unwind::Error::native_python_merge_alignment_failed(
            chronon_unwind::MergeAlignmentCause::TooFewPythonFrames {
                python_groups: 1,
                eval_frames: 2,
            },
        );
        let mapped = map_sample_error(err);
        match mapped {
            Error::Sample { source } => {
                let message = source.to_string();
                assert!(message.contains("Native/Python stack merge alignment failed"));
                assert!(matches!(
                    source,
                    chronon_unwind::Error::NativePythonMergeAlignmentFailed {
                        source: chronon_unwind::MergeAlignmentCause::TooFewPythonFrames {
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
                source: chronon_process::Error::permission_denied(
                    "ptrace seize failed: Operation not permitted",
                )
                .into(),
            }
        );
        assert!(rendered.contains("permission denied"));
        assert!(rendered.contains("ptrace seize failed"));
    }
}

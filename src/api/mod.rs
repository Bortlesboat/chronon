//! Public API for low-allocation stack sampling.
//!
//! This module provides a simple, ergonomic API for sampling live Python
//! processes, optionally with native C/C++/Rust frames.
//! The unwinder reuses its caches and scratch buffers across repeated samples.

mod error;
/// Clock and deadline helpers shared by sampling loops.
pub mod timing;

pub use error::Error;

pub(crate) use error::map_sample_error;
use error::{map_attach_error, Result};

use crate::{HybridUnwinder, ProfilingMode, PythonUnwinder, UnwinderConfig};

/// Options applied when a [`Sampler`] attaches to a process.
#[derive(Clone, Copy, Default)]
pub struct SamplingOptions {
    /// Include subinterpreters as well as the main interpreter.
    pub subinterpreters: bool,
    /// Select which thread states produce samples.
    pub mode: ProfilingMode,
    /// Include native frames around Python frames.
    pub native: bool,
    /// Wait for contended thread stops instead of skipping the sample.
    pub blocking: bool,
    /// Include the current Python opcode in each Python frame.
    pub opcodes: bool,
}

impl SamplingOptions {
    fn unwinder_config(self) -> UnwinderConfig {
        let mut config = UnwinderConfig::default();
        config.python.frame_cache = Some(crate::FrameCacheConfig::default());
        self.apply_to(&mut config);
        config
    }

    /// Apply the sampling fields without replacing unrelated unwinder settings.
    pub fn apply_to(self, config: &mut UnwinderConfig) {
        config.profiling.set_mode(self.mode);
        config.profiling.blocking = self.blocking;
        config.native.enabled = self.native;
        config.python.opcodes = self.opcodes;
        config.python.subinterpreters = self.subinterpreters;
    }
}

/// Keeps the Python and hybrid implementations behind one stable sampler API.
#[cfg(not(feature = "capture"))]
enum SamplerUnwinder {
    Python(Box<InitializedPythonUnwinder>),
    Hybrid(Box<InitializedHybridUnwinder>),
}

#[cfg(not(feature = "capture"))]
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

#[cfg(feature = "capture")]
type SamplerUnwinder = crate::profiler::unwinder::InitializedAnyUnwinder;

/// Main entry point for stack sampling.
///
/// Owns the unwinder state and its frame caches.
pub struct Sampler {
    unwinder: SamplerUnwinder,
}

impl Sampler {
    #[cfg(feature = "capture")]
    pub fn capture_unwinder(&mut self) -> &mut crate::capture::unwinder::InitializedAnyUnwinder {
        &mut self.unwinder
    }

    /// Attach to `pid` and initialize the selected Python or hybrid unwinder.
    pub fn attach(pid: i32, options: SamplingOptions) -> Result<Self> {
        let unwinder_config = options.unwinder_config();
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

        Ok(Self { unwinder })
    }

    /// Returns a complete batch in interpreter/thread order. Cached frame storage
    /// remains shared; retaining a batch does not prevent subsequent sampling.
    pub fn sample(&mut self) -> Result<Vec<crate::InterpreterResult>> {
        self.unwinder.get_stack_trace().map_err(map_sample_error)
    }

    /// Get the Python version of the attached process.
    ///
    /// Returns (major, minor, micro) version tuple.
    #[inline]
    pub fn python_version(&self) -> (u32, u32, u32) {
        #[cfg(not(feature = "capture"))]
        {
            self.unwinder.python_version()
        }
        #[cfg(feature = "capture")]
        {
            self.unwinder.sampling_python_version()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_defaults_to_python_only_config() {
        let config = SamplingOptions::default().unwinder_config();

        assert!(!config.native.enabled);
        assert!(!config.python.subinterpreters);
        assert!(config.python.frame_cache.is_some());
        assert!(!config.profiling.skip_non_matching_threads);
    }

    #[test]
    fn sampling_options_preserve_custom_unwinder_settings() {
        let options = SamplingOptions {
            subinterpreters: true,
            mode: ProfilingMode::Cpu,
            native: true,
            blocking: true,
            opcodes: true,
        };
        let mut customized = UnwinderConfig::default();
        customized.python.gc = true;
        customized.python.track_imports = true;
        customized.profiling.capture_syscalls = true;
        customized.collect_stats = true;
        let mut expected = customized;
        expected.profiling.mode = ProfilingMode::Cpu;
        expected.profiling.skip_non_matching_threads = true;
        expected.profiling.blocking = true;
        expected.native.enabled = true;
        expected.python.opcodes = true;
        expected.python.subinterpreters = true;
        options.apply_to(&mut customized);
        assert_eq!(customized, expected);
    }

    #[test]
    fn sampling_modes_derive_thread_selection() {
        for mode in [
            ProfilingMode::Wall,
            ProfilingMode::Cpu,
            ProfilingMode::Gil,
            ProfilingMode::All,
            ProfilingMode::Exception,
        ] {
            let config = SamplingOptions {
                mode,
                ..Default::default()
            }
            .unwinder_config();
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
            chronon_unwind::MergeAlignmentCause::MissingEntryFrame,
        );
        let mapped = map_sample_error(err);
        match mapped {
            Error::Sample { source } => {
                let message = source.to_string();
                assert!(message.contains("Native/Python stack merge alignment failed"));
                assert!(matches!(
                    source,
                    chronon_unwind::Error::NativePythonMergeAlignmentFailed {
                        source: chronon_unwind::MergeAlignmentCause::MissingEntryFrame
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

#[cfg(not(feature = "capture"))]
use crate::{InitializedHybridUnwinder, InitializedPythonUnwinder};

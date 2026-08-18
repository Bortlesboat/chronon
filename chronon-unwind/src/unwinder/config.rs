//! Unwinder configuration and statistics types.

use std::num::NonZeroUsize;
use std::time::Duration;

use crate::native::NativeConfig;
use crate::stats::SampleErrorStats;
use crate::FrameCacheConfig;

const DEFAULT_NATIVE_STACK_SIZE: usize = 128 * 1024;
const MAX_NATIVE_STACK_SIZE: usize = 16 * 1024 * 1024;

/// Specifies the profiling mode for stack sampling.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ProfilingMode {
    /// Every thread, without reading the OS scheduler state, so `ON_CPU` is
    /// never set. The mode for wall-clock profiling.
    #[default]
    Wall = 0,
    /// Only threads the OS reports as running on a core.
    Cpu = 1,
    /// Only the thread holding the GIL.
    Gil = 2,
    /// Every thread, as `Wall`, plus the scheduler state read, so samples carry
    /// `ON_CPU` as well. That bit is the only difference from `Wall`.
    All = 3,
    /// Only threads with a live exception. Needs Python 3.15: earlier versions
    /// either do not export the offsets this reads or, for a patched 3.12, give
    /// them different semantics, so they are excluded by version.
    Exception = 4,
}

/// Specifies which threads to profile during stack unwinding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThreadSelection {
    /// Profile all threads in the process.
    AllThreads,
    /// Profile only the main thread.
    MainThread,
    /// Profile only the currently active thread.
    OnlyActive,
}

impl From<ProfilingMode> for ThreadSelection {
    fn from(mode: ProfilingMode) -> Self {
        match mode {
            ProfilingMode::Gil => Self::OnlyActive,
            ProfilingMode::Wall
            | ProfilingMode::Cpu
            | ProfilingMode::All
            | ProfilingMode::Exception => Self::AllThreads,
        }
    }
}

/// Profiling behavior configuration.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ProfilingConfig {
    /// Profiling mode (Wall, Cpu, Gil, Exception, All).
    pub mode: ProfilingMode,
    /// Enable blocking mode: suspend all threads during sampling.
    ///
    /// When enabled, the process is suspended before each sample to prevent
    /// "torn stacks" - inconsistent stack traces caused by threads moving
    /// while being sampled.
    ///
    /// Platform behavior:
    /// - macOS: Uses `task_suspend()` for atomic all-thread suspension
    /// - Linux: Uses batched ptrace SEIZE+INTERRUPT for all threads
    pub blocking: bool,
    /// Capture syscall registers while a Linux thread is stopped.
    pub capture_syscalls: bool,
    /// Skip threads that don't match the profiling mode criteria.
    pub skip_non_matching_threads: bool,
}

/// Native (C/Rust) stack unwinding configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativeUnwindConfig {
    /// Enable native stack unwinding.
    pub enabled: bool,
    /// Native stack capture size in bytes for live processes.
    ///
    /// This bounds the captured stack on Linux. On macOS it sizes the initial
    /// read window, with later reads falling back to task memory. Core-file
    /// unwinding does not use it. Must be at most 16 MiB.
    pub stack_size: NativeStackSize,
    /// Native symbol detail to request.
    pub symbolization_mode: crate::native::NativeSymbolizationMode,
    /// Expand inline call sites during native symbolization.
    pub inline_frames: bool,
    /// Maximum number of native frames to unwind before truncating.
    pub max_frames: NonZeroUsize,
    /// Drop non-eval Python runtime native frames before merge/output.
    ///
    /// This preserves the visible output of collectors that hide Python
    /// runtime frames while avoiding repeated merge and collector work for
    /// frames that would be filtered later. Eval frames are retained so hybrid
    /// Python/native alignment remains correct.
    pub hide_python_runtime: bool,
    /// Include pure native threads (not registered with Python) in sampling.
    ///
    /// When enabled, threads created via `pthread_create`, `std::thread`, etc.
    /// that are not registered with Python's interpreter will also be sampled
    /// with native-only stacks.
    pub include_native_threads: bool,
}

impl Default for NativeUnwindConfig {
    fn default() -> Self {
        let native = NativeConfig::default();
        Self {
            enabled: false,
            stack_size: NativeStackSize::default(),
            symbolization_mode: native.symbolization_mode,
            inline_frames: native.inline_frames,
            max_frames: native.max_frames,
            hide_python_runtime: native.hide_python_runtime,
            include_native_threads: false,
        }
    }
}

impl From<NativeUnwindConfig> for NativeConfig {
    fn from(config: NativeUnwindConfig) -> Self {
        let NativeUnwindConfig {
            enabled: _,
            stack_size: _,
            symbolization_mode,
            inline_frames,
            max_frames,
            hide_python_runtime,
            include_native_threads: _,
        } = config;
        NativeConfig {
            symbolization_mode,
            inline_frames,
            max_frames,
            hide_python_runtime,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativeStackSize(NonZeroUsize);

#[derive(Debug, thiserror::Error)]
pub enum NativeStackSizeError {
    #[error("native stack size must be greater than zero")]
    Zero,
    #[error("native stack size must be at most {maximum} bytes, got {actual}")]
    ExceedsMaximum { actual: usize, maximum: usize },
}

impl NativeStackSize {
    #[must_use]
    pub const fn get(self) -> NonZeroUsize {
        self.0
    }
}

impl TryFrom<usize> for NativeStackSize {
    type Error = NativeStackSizeError;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        let value = NonZeroUsize::new(value).ok_or(NativeStackSizeError::Zero)?;
        if value.get() > MAX_NATIVE_STACK_SIZE {
            return Err(NativeStackSizeError::ExceedsMaximum {
                actual: value.get(),
                maximum: MAX_NATIVE_STACK_SIZE,
            });
        }
        Ok(Self(value))
    }
}

impl Default for NativeStackSize {
    fn default() -> Self {
        const DEFAULT: NonZeroUsize = match NonZeroUsize::new(DEFAULT_NATIVE_STACK_SIZE) {
            Some(value) => value,
            None => NonZeroUsize::MIN,
        };
        Self(DEFAULT)
    }
}

/// Python-specific unwinding options.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PythonUnwindConfig {
    /// Include GC frames in stack traces.
    pub gc: bool,
    /// Include bytecode opcode information.
    pub opcodes: bool,
    /// Frame-cache limits, or `None` to disable frame caching.
    pub frame_cache: Option<FrameCacheConfig>,
    /// Collect Python local variables for dump-style output, at the given
    /// rendering detail. `None` disables collection.
    pub locals: Option<chronon_python_engine::LocalRenderMode>,
    /// Synthesize `<import foo.bar>` frames around importlib bootstrap regions.
    pub track_imports: bool,
}

/// Configuration for the remote unwinder.
///
/// Groups related settings into logical subconfigs:
/// - `profiling`: Sampling mode and filtering
/// - `native`: Native stack unwinding settings
/// - `python`: Python-specific options
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct UnwinderConfig {
    /// Platform-specific attach knobs, opaque to this layer.
    pub attach: chronon_process::ProcessAttachOptions,
    /// Profiling behavior settings.
    pub profiling: ProfilingConfig,
    /// Native stack unwinding settings.
    pub native: NativeUnwindConfig,
    /// Python-specific settings.
    pub python: PythonUnwindConfig,
    /// Collect detailed statistics during sampling.
    pub collect_stats: bool,
}

#[derive(Default)]
pub struct PhaseTimingStats {
    /// Time spent issuing stop/resume control operations.
    pub suspend_control: Duration,
    /// Time spent capturing native registers/stack snapshots.
    pub native_capture: Duration,
    /// Time spent unwinding Python frames.
    pub python_unwind: Duration,
    /// Time spent producing raw native stacks.
    pub native_unwind: Duration,
    /// Time spent resolving native symbols for raw stacks.
    pub symbolization: Duration,
    /// Time spent merging Python and native stacks.
    pub merge: Duration,
}

impl PhaseTimingStats {
    /// All phases as labeled durations. The exhaustive destructure ensures a
    /// compile error when a new field is added but not listed here.
    pub fn phases(&self) -> [(&'static str, Duration); 6] {
        let Self {
            suspend_control,
            native_capture,
            python_unwind,
            native_unwind,
            symbolization,
            merge,
        } = *self;
        [
            ("Suspend control", suspend_control),
            ("Native capture", native_capture),
            ("Python unwind", python_unwind),
            ("Native unwind", native_unwind),
            ("Symbolization", symbolization),
            ("Merge", merge),
        ]
    }
}

/// Accumulate elapsed time of `$body` into `$slot` when `$enabled` is true.
/// Returns the value produced by `$body` regardless of the flag.
///
/// Callers usually point `$slot` at `self.stats.phase_timing.<field>` while
/// `$body` pokes at the rest of `self`, since Rust gets very principled about
/// split borrows the moment you actually need one.
///
/// `$body` is evaluated inside an internal closure so `?` and `return` remain
/// local to the timed expression and the elapsed time is still accumulated.
/// `break` and `continue` are not supported inside the timed body. Apparently
/// some luxuries are still out of scope.
#[macro_export]
macro_rules! time_phase {
    ($enabled:expr, $slot:expr, $body:expr) => {{
        fn __chronon_time_phase_call<T, F: FnOnce() -> T>(f: F) -> T {
            f()
        }

        if $enabled {
            let started_at = std::time::Instant::now();
            let result = __chronon_time_phase_call(|| $body);
            $slot += started_at.elapsed();
            result
        } else {
            __chronon_time_phase_call(|| $body)
        }
    }};
}

/// Statistics collected during unwinding operations.
#[derive(Default)]
pub struct UnwinderStats {
    /// Total number of sampling attempts.
    pub total_samples: u64,
    pub memory_reads: u64,
    pub memory_bytes_read: u64,
    /// Cumulative time target threads spent stopped during sampling.
    ///
    /// Measured from *after* the stop syscall returns (thread confirmed stopped)
    /// to *after* the resume syscall returns. Does not include the stop syscall
    /// latency itself, which is accounted for in `phase_timing.suspend_control`.
    /// Because this accumulates per-thread durations, it can exceed wall time
    /// when multiple threads are stopped sequentially.
    pub target_stop_time: Duration,
    /// Non-overlapping phase timings that break down profiler work.
    pub phase_timing: PhaseTimingStats,
    /// Number of TLBC lookups that failed (free-threaded Python only).
    pub tlbc_lookup_failures: u64,
    /// Detailed error statistics by error type.
    pub error_stats: SampleErrorStats,
}

#[cfg(test)]
mod tests {
    use super::{
        NativeStackSize, NativeUnwindConfig, DEFAULT_NATIVE_STACK_SIZE, MAX_NATIVE_STACK_SIZE,
    };
    use crate::native::NativeConfig;
    use std::num::NonZeroUsize;

    #[test]
    fn native_unwind_default_tracks_native_engine_default() {
        let high_level = NativeUnwindConfig::default();
        let native = crate::native::NativeConfig::default();

        assert_eq!(high_level.stack_size.get().get(), DEFAULT_NATIVE_STACK_SIZE);
        assert_eq!(high_level.symbolization_mode, native.symbolization_mode);
        assert_eq!(high_level.inline_frames, native.inline_frames);
        assert_eq!(high_level.max_frames, native.max_frames);
        assert!(!high_level.enabled);
        assert!(!high_level.hide_python_runtime);
        assert!(!high_level.include_native_threads);
    }

    #[test]
    fn test_unwinder_config_partial_update() {
        let native_defaults = crate::native::NativeConfig::default();
        let config = super::UnwinderConfig {
            python: super::PythonUnwindConfig {
                gc: true,
                ..Default::default()
            },
            collect_stats: true,
            ..Default::default()
        };

        let expected = super::UnwinderConfig {
            attach: chronon_process::ProcessAttachOptions::default(),
            profiling: super::ProfilingConfig {
                mode: super::ProfilingMode::Wall,
                blocking: false,
                capture_syscalls: false,
                skip_non_matching_threads: false,
            },
            native: NativeUnwindConfig {
                enabled: false,
                stack_size: crate::NativeStackSize::default(),
                symbolization_mode: native_defaults.symbolization_mode,
                inline_frames: native_defaults.inline_frames,
                max_frames: native_defaults.max_frames,
                hide_python_runtime: native_defaults.hide_python_runtime,
                include_native_threads: false,
            },
            python: super::PythonUnwindConfig {
                gc: true,
                opcodes: false,
                frame_cache: None,
                locals: None,
                track_imports: false,
            },
            collect_stats: true,
        };
        assert_eq!(config, expected);
    }

    #[test]
    fn native_stack_size_rejects_oversized_value() {
        assert!(NativeStackSize::try_from(MAX_NATIVE_STACK_SIZE + 1).is_err());
    }

    #[test]
    fn native_unwind_config_materializes_native_engine_config() {
        let Ok(stack_size) = NativeStackSize::try_from(4096) else {
            panic!("valid native stack size was rejected");
        };
        let Some(max_frames) = NonZeroUsize::new(2048) else {
            panic!("valid native max frame count was rejected");
        };
        let config = NativeUnwindConfig {
            enabled: true,
            stack_size,
            symbolization_mode: crate::native::NativeSymbolizationMode::Functions,
            inline_frames: false,
            max_frames,
            hide_python_runtime: true,
            include_native_threads: true,
        };

        let native = NativeConfig::from(config);

        assert_eq!(
            native.symbolization_mode,
            crate::native::NativeSymbolizationMode::Functions
        );
        assert!(!native.inline_frames);
        assert_eq!(native.max_frames.get(), 2048);
        assert!(native.hide_python_runtime);
    }

    #[test]
    fn zero_stack_size_is_rejected() {
        assert!(NativeStackSize::try_from(0).is_err());
    }
}

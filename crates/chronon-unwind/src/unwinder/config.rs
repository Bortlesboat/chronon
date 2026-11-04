//! Unwinder configuration and statistics types.

use std::num::NonZeroUsize;
use std::time::Duration;

use crate::stats::SampleErrorStats;
use crate::FrameCacheConfig;
use crate::NativeConfig;
pub use chronon_process::ProfilingMode;

const DEFAULT_NATIVE_STACK_SIZE: usize = 128 * 1024;
const MAX_NATIVE_STACK_SIZE: usize = 16 * 1024 * 1024;

/// Specifies which threads to profile during stack unwinding.
/// Select the starting point for CPython thread traversal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThreadSelection {
    /// Profile all threads in the process.
    AllThreads,
    /// Profile only the main thread.
    MainThread,
    /// Profile each locked interpreter's current GIL holder.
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
    /// Stop each selected thread while its state is read.
    ///
    /// This reduces inconsistent stacks caused by a sampled thread moving
    /// during the read. Threads are stopped one at a time with ptrace on Linux
    /// or `thread_suspend` on macOS.
    pub blocking: bool,
    /// Capture syscall registers while a Linux thread is stopped.
    pub capture_syscalls: bool,
    /// Skip threads that don't match the profiling mode criteria.
    pub skip_non_matching_threads: bool,
    /// Read the OpenTelemetry span each Linux thread publishes.
    pub otel_thread_context: bool,
}

impl ProfilingConfig {
    /// Set the mode and its default thread-filtering policy.
    pub fn set_mode(&mut self, mode: ProfilingMode) {
        self.mode = mode;
        self.skip_non_matching_threads = !matches!(mode, ProfilingMode::Wall | ProfilingMode::All);
    }
}

/// Native (C/Rust) stack unwinding configuration.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NativeUnwindConfig {
    /// Enable native stack unwinding.
    pub enabled: bool,
    /// Native stack capture size in bytes for live processes.
    ///
    /// This bounds the captured stack on Linux. On macOS it sizes the initial
    /// read window, with later reads falling back to task memory. Core-file
    /// unwinding does not use it. Must be at most 16 MiB.
    pub stack_size: NativeStackSize,
    /// Options passed to the native unwind engine.
    pub engine: NativeConfig,
    /// Include pure native threads (not registered with Python) in sampling.
    ///
    /// When enabled, threads created via `pthread_create`, `std::thread`, etc.
    /// that are not registered with Python's interpreter will also be sampled
    /// with native-only stacks.
    pub include_native_threads: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
/// Validated native stack capture size for live targets.
pub struct NativeStackSize(NonZeroUsize);

#[derive(Debug, thiserror::Error)]
/// Invalid native stack capture size.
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
    /// Include all interpreters. By default only interpreter ID zero is sampled.
    pub subinterpreters: bool,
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
/// Cumulative time spent in non-overlapping sampling phases.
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
    /// Remote memory-read operations.
    pub memory_reads: u64,
    /// Bytes requested by remote memory reads.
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
    /// Extra Python walks started after a retryable acquisition failure.
    pub python_walk_retries: u64,
    /// Samples whose Python walk only succeeded on a retry.
    pub python_walk_retry_recoveries: u64,
    /// Detailed error statistics by error type.
    pub error_stats: SampleErrorStats,
}

#[cfg(test)]
mod tests {
    use super::{
        NativeStackSize, NativeUnwindConfig, DEFAULT_NATIVE_STACK_SIZE, MAX_NATIVE_STACK_SIZE,
    };

    #[test]
    fn native_unwind_default_tracks_native_engine_default() {
        let high_level = NativeUnwindConfig::default();
        let native = chronon_native_engine::NativeConfig::default();

        assert_eq!(high_level.stack_size.get().get(), DEFAULT_NATIVE_STACK_SIZE);
        assert_eq!(high_level.engine, native);
        assert!(!high_level.enabled);
        assert!(!high_level.include_native_threads);
    }

    #[test]
    fn test_unwinder_config_partial_update() {
        let native_defaults = chronon_native_engine::NativeConfig::default();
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
                otel_thread_context: false,
            },
            native: NativeUnwindConfig {
                enabled: false,
                stack_size: crate::NativeStackSize::default(),
                engine: native_defaults,
                include_native_threads: false,
            },
            python: super::PythonUnwindConfig {
                gc: true,
                opcodes: false,
                frame_cache: None,
                locals: None,
                track_imports: false,
                subinterpreters: false,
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
    fn zero_stack_size_is_rejected() {
        assert!(NativeStackSize::try_from(0).is_err());
    }
}

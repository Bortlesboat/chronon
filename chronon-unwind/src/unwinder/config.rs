//! Unwinder configuration and statistics types.

use crate::stats::SampleErrorStats;
use chronon_python_engine::constants::DEFAULT_NATIVE_STACK_SIZE;
use chronon_python_engine::ProfilingMode;

/// Profiling behavior configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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
    /// Only sample the currently active thread.
    pub only_active_thread: bool,
    /// Skip threads that don't match the profiling mode criteria.
    pub skip_non_matching_threads: bool,
}

/// Native (C/Rust) stack unwinding configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeUnwindConfig {
    /// Enable native stack unwinding.
    pub enabled: bool,
    /// Maximum native stack size in bytes.
    pub stack_size: usize,
    /// Enable symbol resolution for native frames.
    pub symbolize: bool,
    /// Include pure native threads (not registered with Python) in sampling.
    ///
    /// When enabled, threads created via `pthread_create`, `std::thread`, etc.
    /// that are not registered with Python's interpreter will also be sampled
    /// with native-only stacks.
    pub include_native_threads: bool,
}

impl Default for NativeUnwindConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            stack_size: DEFAULT_NATIVE_STACK_SIZE,
            symbolize: true,
            include_native_threads: false,
        }
    }
}

/// Python-specific unwinding options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PythonUnwindConfig {
    /// Include GC frames in stack traces.
    pub gc: bool,
    /// Include bytecode opcode information.
    pub opcodes: bool,
    /// Enable frame caching for faster repeated samples.
    pub cache_frames: bool,
    /// Collect Python local variables for dump-style output.
    pub locals: bool,
}

/// Debug and statistics options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DebugConfig {
    /// Enable debug output.
    pub debug: bool,
    /// Collect detailed statistics during sampling.
    pub collect_stats: bool,
}

/// Configuration for the remote unwinder.
///
/// Groups related settings into logical subconfigs:
/// - `profiling`: Sampling mode and thread selection
/// - `native`: Native stack unwinding settings
/// - `python`: Python-specific options
/// - `debug`: Debug and statistics settings
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnwinderConfig {
    /// Profiling behavior settings.
    pub profiling: ProfilingConfig,
    /// Native stack unwinding settings.
    pub native: NativeUnwindConfig,
    /// Python-specific settings.
    pub python: PythonUnwindConfig,
    /// Debug and statistics settings.
    pub debug: DebugConfig,
}

impl UnwinderConfig {
    /// Get the profiling mode.
    #[inline]
    #[must_use]
    pub fn mode(&self) -> ProfilingMode {
        self.profiling.mode
    }

    /// Check if native unwinding is enabled.
    #[inline]
    #[must_use]
    pub fn native_enabled(&self) -> bool {
        self.native.enabled
    }

    /// Check if blocking mode is enabled.
    #[inline]
    #[must_use]
    pub fn blocking(&self) -> bool {
        self.profiling.blocking
    }

    /// Check if frame caching is enabled.
    #[inline]
    #[must_use]
    pub fn cache_frames(&self) -> bool {
        self.python.cache_frames
    }

    /// Check if stats collection is enabled.
    #[inline]
    #[must_use]
    pub fn collect_stats(&self) -> bool {
        self.debug.collect_stats
    }

    /// Check if native threads should be included in sampling.
    #[inline]
    #[must_use]
    pub fn include_native_threads(&self) -> bool {
        self.native.include_native_threads
    }
}

/// Statistics collected during unwinding operations.
#[derive(Debug, Clone, Default)]
pub struct UnwinderStats {
    /// Total number of sampling attempts.
    pub total_samples: u64,
    /// Samples that successfully produced at least one frame.
    pub successful_samples: u64,
    /// Samples that failed to produce any frames.
    pub failed_samples: u64,
    pub frames_read_from_memory: u64,
    pub memory_reads: u64,
    pub memory_bytes_read: u64,
    /// Number of TLBC lookups that failed (free-threaded Python only).
    pub tlbc_lookup_failures: u64,
    /// Detailed error statistics by error type.
    pub error_stats: SampleErrorStats,
}

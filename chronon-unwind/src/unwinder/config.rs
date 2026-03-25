//! Unwinder configuration and statistics types.

use crate::native::NativeConfig;
use crate::stats::SampleErrorStats;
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
    ///
    /// The native engine internally stores this as `u32`, so values above
    /// `u32::MAX` (~4 GiB) will be clamped. The CLI enforces a 16 MiB ceiling,
    /// but programmatic callers should stay within that range.
    pub stack_size: usize,
    /// Enable symbol resolution for native frames.
    pub symbolize: bool,
    /// Expand inline call sites during native symbolization.
    pub inline_frames: bool,
    /// Maximum number of native frames to unwind before truncating.
    pub max_frames: usize,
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
            stack_size: native.stack_size as usize,
            symbolize: native.symbolize,
            inline_frames: native.inline_frames,
            max_frames: native.max_frames,
            include_native_threads: false,
        }
    }
}

impl NativeUnwindConfig {
    #[must_use]
    pub fn capture_stack_size(self) -> usize {
        self.stack_size
    }

    #[must_use]
    pub fn native_engine_config(self) -> NativeConfig {
        debug_assert!(
            self.stack_size <= u32::MAX as usize,
            "stack_size {} exceeds u32::MAX; the CLI caps this at 16 MiB",
            self.stack_size
        );
        NativeConfig {
            stack_size: u32::try_from(self.stack_size).unwrap_or(u32::MAX),
            symbolize: self.symbolize,
            inline_frames: self.inline_frames,
            max_frames: self.max_frames,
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

#[cfg(test)]
mod tests {
    use super::NativeUnwindConfig;

    #[test]
    fn native_unwind_default_tracks_native_engine_default() {
        let high_level = NativeUnwindConfig::default();
        let native = crate::native::NativeConfig::default();

        assert_eq!(high_level.stack_size, native.stack_size as usize);
        assert_eq!(high_level.symbolize, native.symbolize);
        assert_eq!(high_level.inline_frames, native.inline_frames);
        assert_eq!(high_level.max_frames, native.max_frames);
        assert!(!high_level.enabled);
        assert!(!high_level.include_native_threads);
    }

    // On 64-bit platforms, verify that oversized stack_size triggers a
    // debug_assert in native_engine_config(). In release builds this would
    // clamp to u32::MAX instead.
    #[cfg(target_pointer_width = "64")]
    #[test]
    #[should_panic(expected = "exceeds u32::MAX")]
    fn native_engine_config_panics_on_oversized_stack_in_debug() {
        let config = NativeUnwindConfig {
            stack_size: u32::MAX as usize + 1,
            ..Default::default()
        };
        let _ = config.native_engine_config();
    }

    #[test]
    fn native_unwind_config_materializes_native_engine_config() {
        let config = NativeUnwindConfig {
            enabled: true,
            stack_size: 4096,
            symbolize: false,
            inline_frames: false,
            max_frames: 2048,
            include_native_threads: true,
        };

        let native = config.native_engine_config();

        assert_eq!(native.stack_size, 4096);
        assert!(!native.symbolize);
        assert!(!native.inline_frames);
        assert_eq!(native.max_frames, 2048);
    }
}

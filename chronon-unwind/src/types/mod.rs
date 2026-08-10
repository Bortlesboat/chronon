//! Core types for the chronon profiler.

pub(crate) mod frame;

pub(crate) use chronon_process::NativeThreadId;
pub(crate) use frame::{FrameCacheAnchor, FrameInfo, FrameWalkContext, LocationInfo};
pub use frame::{FrameList, FrameListIter, FrameRef};

#[cfg(test)]
mod tests {
    use crate::unwinder::{
        NativeUnwindConfig, ProfilingConfig, ProfilingMode, PythonUnwindConfig, UnwinderConfig,
    };

    #[test]
    fn test_unwinder_config_partial_update() {
        let native_defaults = crate::native::NativeConfig::default();
        let config = UnwinderConfig {
            python: PythonUnwindConfig {
                gc: true,
                ..Default::default()
            },
            collect_stats: true,
            ..Default::default()
        };

        let expected = UnwinderConfig {
            attach: chronon_process::ProcessAttachOptions::default(),
            profiling: ProfilingConfig {
                mode: ProfilingMode::Wall,
                blocking: false,
                capture_syscalls: false,
                skip_non_matching_threads: false,
            },
            native: NativeUnwindConfig {
                enabled: false,
                stack_size: crate::NativeStackSize::default(),
                symbolize: native_defaults.symbolize,
                inline_frames: native_defaults.inline_frames,
                max_frames: native_defaults.max_frames,
                hide_python_runtime: native_defaults.hide_python_runtime,
                include_native_threads: false,
            },
            python: PythonUnwindConfig {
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
}

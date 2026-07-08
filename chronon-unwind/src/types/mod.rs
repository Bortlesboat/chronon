//! Core types for the chronon profiler.

pub mod frame;

pub use chronon_process::{
    Error, ErrorContext, NativeThreadId, RemoteAddress, Result, StructOffset,
};
pub use chronon_python_engine::buffer::{
    get_member_address, get_member_i32, get_member_i64, get_member_i8, get_member_isize,
    get_member_u32, get_member_u64, get_member_usize,
};
pub use chronon_python_engine::constants::*;
pub use chronon_python_engine::TLBCIndex;
pub use chronon_python_engine::{
    CodeObjectAddr, FrameAddr, InterpreterStateAddr, ObjectAddr, ObjectType, ThreadStateAddr,
};
pub use chronon_python_engine::{FrameInfo, LocationInfo, SYNTHETIC_FILENAME};
pub use chronon_python_engine::{ProfilingMode, ThreadSelection};
pub use frame::{
    FrameList, FrameListAllIter, FrameListAllStackIter, FrameListFlamegraphIter, FrameListIter,
    FrameRef, FrameWalkContext, StackChunkInfo, StackChunkList,
};

/// Helper module for address-related utilities used by internal APIs.
pub mod address {
    pub use chronon_process::{AddressDiff, NativeThreadId, RemoteAddress, StructOffset};
    pub use chronon_python_engine::types::address::*;
}

/// Helper module re-exporting common internal utilities.
pub mod helpers {
    pub use chronon_python_engine::buffer::*;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unwinder::{
        DebugConfig, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig, UnwinderConfig,
    };

    fn thread_id() -> NativeThreadId {
        let Ok(thread_id) = NativeThreadId::try_from(42) else {
            panic!("valid native thread id was rejected");
        };
        thread_id
    }

    #[test]
    fn test_unwinder_config_partial_update() {
        let native_defaults = crate::native::NativeConfig::default();
        let config = UnwinderConfig {
            python: PythonUnwindConfig {
                gc: true,
                ..Default::default()
            },
            debug: DebugConfig {
                collect_stats: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let expected = UnwinderConfig {
            profiling: ProfilingConfig {
                mode: ProfilingMode::Wall,
                blocking: false,
                only_active_thread: false,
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
                cache_frames: false,
                locals: false,
                track_imports: false,
                locals_mode: chronon_python_engine::LocalRenderMode::Normal,
            },
            debug: DebugConfig {
                debug: false,
                collect_stats: true,
            },
        };
        assert_eq!(config, expected);
    }

    #[test]
    fn test_frame_walk_context_struct_literal() {
        let ctx = FrameWalkContext {
            initial_frame: FrameAddr::new(0x1000),
            base_frame: FrameAddr::NULL,
            gc_frame: FrameAddr::NULL,
            last_profiled_frame: FrameAddr::NULL,
            thread_id: thread_id(),
            max_addrs: FRAME_CACHE_MAX_FRAMES,
        };

        let expected = FrameWalkContext {
            initial_frame: FrameAddr::new(0x1000),
            base_frame: FrameAddr::NULL,
            gc_frame: FrameAddr::NULL,
            last_profiled_frame: FrameAddr::NULL,
            thread_id: thread_id(),
            max_addrs: FRAME_CACHE_MAX_FRAMES,
        };
        assert_eq!(ctx, expected);
    }

    #[test]
    fn test_frame_walk_context_debug() {
        let ctx = FrameWalkContext {
            initial_frame: FrameAddr::new(0x1000),
            base_frame: FrameAddr::NULL,
            gc_frame: FrameAddr::NULL,
            last_profiled_frame: FrameAddr::NULL,
            thread_id: thread_id(),
            max_addrs: FRAME_CACHE_MAX_FRAMES,
        };

        let debug_str = format!("{ctx:?}");
        assert!(debug_str.contains("FrameWalkContext"));
        assert!(debug_str.contains("initial_frame"));
    }
}

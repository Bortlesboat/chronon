//! Platform-independent data model for chronon samples.
//!
//! These types describe what a sample contains -- Python and native frames,
//! merged stacks, thread status flags, and remote addresses -- without
//! depending on how the sample was captured. Capture crates produce them and
//! output crates consume them, so readers and writers of profile files do not
//! need the process-access stack (ptrace, Mach, procfs).
//!
//! `chronon-process` re-exports every item here, so existing
//! `chronon_process::FrameInfo`-style paths keep working.

mod address;
mod frame;
mod native;
mod sample;
mod stack;

pub use address::{InvalidNativeThreadId, NativeThreadId, RemoteAddress, StructOffset};
pub use frame::{EntryFrameState, FrameInfo, LocationInfo, SYNTHETIC_FILENAME};
pub use native::{
    unresolved_module_display_name, NativeFrame, NativeFrameKind, NativeFrameResolution,
    NativeModule, NativeModuleBase, NativeModuleRef, NativeOffsetOrigin, NativeSymbol,
    NativeSymbolPath, NativeSymbolRef, SourceLocation, UnresolvedFrameIdentity,
};
pub use sample::{ActivityRank, CpuState, ProfilingMode, ThreadStatus, TraceContext};
pub use stack::{FrameList, FrameListIter, FrameRef, HybridFrame};

/// Index of the basename within a path string, or 0 if no `/` is present.
#[inline]
#[must_use]
pub fn basename_start(path: &str) -> usize {
    memchr::memrchr(b'/', path.as_bytes()).map_or(0, |index| index + 1)
}

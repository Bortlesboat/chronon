//! Profile replay mechanics.

mod discovery;
pub mod driver;
mod error;
pub mod frame_table;
mod merge;
mod single;
pub mod types;

pub use discovery::{discover_merge_sources, MergeDiscoveryError, MergeSourceInput};
pub use driver::{IdentityReplayPolicy, ReplayDriver, ReplayIdentity, ReplayPolicy};
pub use error::ReplayError;
pub use frame_table::FrameTableBuilder;
pub use merge::agreed_profiler_version;
pub use merge::{
    build_merged_replay, prepare_bundle_replay, validate_replay_output_path, BundleReplayError,
    MergeBundleOutcome, MergeReplayProgress, MergeSource, MergeWorkflowError, ReplayOutputError,
};
pub use merge::{
    merge_capture_metadata, replay_merged_sources, summarize_merged_sources,
    MergeIdentityNamespaces, MergeReplaySummary,
};
pub use single::{SingleReplay, SingleReplayError};
pub use types::{FrameTable, IdentityGroup, MergeReplayOptions, OutputPid};

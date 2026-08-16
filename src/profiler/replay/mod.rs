//! Profile replay mechanics.

mod discovery;
pub(crate) mod driver;
mod error;
pub(crate) mod frame_table;
mod merge;
mod single;
pub(crate) mod types;

pub(crate) use discovery::{discover_merge_sources, MergeDiscoveryError, MergeSourceInput};
pub(crate) use driver::{
    IdentityReplayPolicy, ReplayDriver, ReplayIdentity, ReplayPolicy, REPLAY_PREPARED_BATCH_LIMIT,
};
pub(crate) use error::ReplayError;
pub(crate) use frame_table::{build_frame_table, build_frame_table_with_interner};
#[cfg(test)]
pub(crate) use merge::agreed_profiler_version;
pub(crate) use merge::{
    build_merged_replay, prepare_bundle_replay, validate_replay_output_path, BundleReplayError,
    MergeBundleOutcome, MergeReplayProgress, MergeSource, MergeWorkflowError, ReplayOutputError,
};
#[cfg(test)]
pub(crate) use merge::{
    merge_capture_metadata, replay_merged_sources, summarize_merged_sources,
    MergeIdentityNamespaces, MergeReplaySummary,
};
pub(crate) use single::{SingleReplay, SingleReplayError};
#[cfg(test)]
pub(crate) use types::ReplayFrame;
pub(crate) use types::{FrameTable, IdentityGroup, MergeReplayOptions, OutputPid};

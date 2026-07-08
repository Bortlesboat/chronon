//! Data types and small utilities shared across the replay paths.
//!
//! Single-source and merged replay share the frame table, merged identity
//! newtypes, replay options, and progress plumbing defined here.

use std::num::NonZeroUsize;
use std::rc::Rc;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use chronon_formats::collectors::binary_format::StatusFlags;
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::FrameInfo;

use crate::cli::collector_factory::ReplayOptions;

pub(super) const REPLAY_PROGRESS_FLUSH_INTERVAL: u64 = 4_096;

/// Whole-profile frame table, owned by a `MergeSource` for the duration of
/// replay. `Box<[T]>` because it never grows once built and we want owned-
/// without-capacity semantics.
pub(super) type FrameTable = Box<[ReplayFrame]>;

#[derive(Default)]
pub(crate) struct MergeReplayOptions {
    pub downsample_stride: Option<NonZeroUsize>,
    pub collector: ReplayOptions,
}

/// Identifies a group of sources that share a real PID namespace; sources from
/// different groups get synthetic PIDs assigned to keep collisions out of the
/// merged output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct IdentityGroup(pub(super) usize);

/// PID written into the merged output. Only [`super::merge::MergeIdentityNamespaces::maybe_map_pid`]
/// can mint one, so it can't be swapped with a raw source PID at a call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct OutputPid(pub(super) i32);

impl std::ops::Deref for OutputPid {
    type Target = i32;
    fn deref(&self) -> &i32 {
        &self.0
    }
}

#[derive(Clone)]
pub(super) enum ReplayFrame {
    Python(FrameInfo),
    Native(ReplayNativeFrame),
}

#[derive(Clone)]
pub(super) struct ReplayNativeFrame {
    pub(super) func_name: Rc<str>,
    pub(super) file_or_module: Rc<str>,
    pub(super) line: Option<u32>,
    pub(super) column: Option<u32>,
}

pub(super) struct ReplayProgress<'a> {
    pb: Option<&'a ProgressBar>,
    pending: u64,
}

impl<'a> ReplayProgress<'a> {
    pub(super) fn new(pb: Option<&'a ProgressBar>) -> Self {
        Self { pb, pending: 0 }
    }

    pub(super) fn inc(&mut self, count: u64) {
        self.pending = self.pending.saturating_add(count);
        if self.pending >= REPLAY_PROGRESS_FLUSH_INTERVAL {
            self.flush();
        }
    }

    pub(super) fn flush(&mut self) {
        if self.pending == 0 {
            return;
        }
        if let Some(pb) = self.pb {
            pb.inc(self.pending);
        }
        self.pending = 0;
    }
}

pub(super) fn new_replay_progress_bar(total: u64) -> ProgressBar {
    let pb = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
    if let Ok(style) = ProgressStyle::with_template(
            "  {bar:40.cyan/bright.black} {percent:>3}% \u{2502} {human_pos}/{human_len} samples \u{2502} {per_sec:.dim} \u{2502} eta {eta}",
        )
    {
        pb.set_style(style.progress_chars("\u{2588}\u{2592}\u{2591}"));
    }
    pb.enable_steady_tick(std::time::Duration::from_millis(100));
    pb
}

pub(super) fn statusflags_to_threadstatus(flags: StatusFlags) -> ThreadStatus {
    ThreadStatus::from_bits_truncate(flags.bits() as u32)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ReplayError {
    #[error("failed to read replay record: {0}")]
    Profile(#[source] chronon_formats::collectors::binary_format::Error),
    #[error("replay collector failed: {0}")]
    Collector(#[source] std::io::Error),
    #[error("ran out of synthetic process IDs for merged replay")]
    SyntheticProcessIdsExhausted,
}

impl From<chronon_formats::collectors::binary_format::Error> for ReplayError {
    fn from(error: chronon_formats::collectors::binary_format::Error) -> Self {
        Self::Profile(error)
    }
}

impl From<std::io::Error> for ReplayError {
    fn from(error: std::io::Error) -> Self {
        Self::Collector(error)
    }
}

//! Data types and small utilities shared across the replay paths.
//!
//! The replay command splits roughly into single-source ([`super::single`]) and
//! multi-source ([`super::merge`]) flavors. Anything both sides need lives here:
//! the frame interner output, the per-record types decoded from the binary
//! spool, identity newtypes for the merge tie-break key, and the progress bar
//! plumbing.

use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::Arc;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use chronon_formats::collectors::binary_format::{encoding::DecodedSample, StatusFlags};
use chronon_unwind::native::HybridStack;
use chronon_unwind::python::stack::ThreadStatus;
use chronon_unwind::types::{FrameInfo, FrameList};

pub(super) const REPLAY_PREPARED_BATCH_LIMIT: usize = 4_096;
pub(super) const REPLAY_PROGRESS_FLUSH_INTERVAL: u64 = 4_096;

/// Stack frame indices (innermost first), shared between samples that have the
/// same stack and across the merge pipeline. `Arc` so the buffer can travel
/// alongside `Send`-bound collector machinery.
pub(super) type SharedFrames = Arc<[u32]>;

/// Whole-profile frame table, owned by a `MergeSource` for the duration of
/// replay. `Box<[T]>` because it never grows once built and we want owned-
/// without-capacity semantics.
pub(super) type FrameTable = Box<[ReplayFrame]>;

/// Decoded Python frame info list cached on the replay thread between adjacent
/// samples that share a stack. `Rc` (not `Arc`) is intentional: the cache is
/// thread-local and we don't want to pay for atomic refcounts on the hot path.
pub(super) type CachedPythonFrames = Rc<Vec<FrameInfo>>;

/// Lexicographic ordering key used to schedule merged sources at every step:
/// the source with the smallest `(timestamp, process_rank, idx)` tuple wins.
pub(super) type MergeKey = (u64, ProcessRank, usize);

#[derive(Default)]
pub(crate) struct MergeReplayOptions {
    pub downsample_stride: Option<NonZeroUsize>,
    pub gecko_skip_idle: bool,
    pub full_filenames: bool,
    pub hide_importlib: bool,
}

/// Stable tie-break key for ordering merged sources at equal timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct ProcessRank(pub(super) usize);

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

pub(super) struct OwnedSampleRecord {
    pub(super) thread_id: u64,
    pub(super) process_id: u32,
    pub(super) timestamp_us: u64,
    pub(super) status: StatusFlags,
    pub(super) frames: SharedFrames,
}

pub(super) struct OwnedRepeatRecord {
    pub(super) thread_id: u64,
    pub(super) process_id: u32,
    pub(super) frames: SharedFrames,
    pub(super) entries: Box<[DecodedSample]>,
    pub(super) next_entry: usize,
}

pub(super) enum OwnedReplayRecord {
    Sample(OwnedSampleRecord),
    Repeat(OwnedRepeatRecord),
}

impl OwnedReplayRecord {
    #[inline]
    pub(super) fn next_timestamp(&self) -> u64 {
        match self {
            Self::Sample(sample) => sample.timestamp_us,
            Self::Repeat(run) => run.entries[run.next_entry].timestamp_us,
        }
    }
}

pub(super) struct CachedReplayFrameList {
    pub(super) frames: SharedFrames,
    pub(super) data: CachedReplayFrameData,
}

pub(super) enum CachedReplayFrameData {
    Python(CachedPythonFrames),
    Hybrid(HybridStack),
}

impl CachedReplayFrameList {
    pub(super) fn to_frame_list(&self) -> FrameList {
        match &self.data {
            CachedReplayFrameData::Python(frames) => FrameList::from_cache(frames.clone()),
            CachedReplayFrameData::Hybrid(stack) => FrameList::from_hybrid(stack.clone()),
        }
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
    pb.set_style(
        ProgressStyle::with_template(
            "  {bar:40.cyan/bright.black} {percent:>3}% \u{2502} {human_pos}/{human_len} samples \u{2502} {per_sec:.dim} \u{2502} eta {eta}",
        )
        .unwrap()
        .progress_chars("\u{2588}\u{2592}\u{2591}"),
    );
    pb.enable_steady_tick(std::time::Duration::from_millis(100));
    pb
}

pub(super) fn statusflags_to_threadstatus(flags: StatusFlags) -> ThreadStatus {
    ThreadStatus::from_bits_truncate(flags.bits() as u32)
}

#[inline]
pub(super) fn replay_effective_pid(sample_process_id: u32, fallback_process_id: i32) -> i32 {
    if sample_process_id == 0 {
        fallback_process_id
    } else {
        sample_process_id as i32
    }
}

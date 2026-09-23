use chronon_formats::collectors::binary_format::{ProfileProcessId, ReplayCursor, ReplayRecordRef};
use chronon_formats::collectors::{PreparedReplay, PreparedSample, PreparedStackId};
use chronon_unwind::{FrameInfo, FrameList, HybridFrame};
use chronon_unwind::{NativeThreadId, ThreadStatus};
use rustc_hash::FxHashMap;

use super::error::ReplayError;

/// Maximum repeated-stack samples prepared before their shared stack.
///
/// Collectors see a batch's sample metadata before its frames. Output string
/// tables depend on that order.
const REPEAT_PREPARE_LIMIT: usize = 4_096;
/// Distinct stacks kept prepared before the collector's stack state is released.
const STACK_CACHE_LIMIT: usize = 16_384;
const REPLAY_PROGRESS_FLUSH_INTERVAL: u64 = 4_096;

#[derive(Clone, Copy)]
/// Process and thread identity presented to the output collector.
pub struct ReplayIdentity {
    pub process_id: i32,
    pub thread_id: u64,
}

/// Maps source identities and selects samples while a replay is decoded.
pub trait ReplayPolicy {
    /// Map one source process and thread into the output namespace.
    fn map_identity(
        &mut self,
        process_id: ProfileProcessId,
        thread_id: NativeThreadId,
    ) -> Result<ReplayIdentity, ReplayError>;

    /// Return whether a sample requested by the collector should be retained.
    fn retain_prepared_sample(&mut self, _identity: ReplayIdentity) -> bool {
        true
    }
}

/// Replay policy that preserves recorded process and thread IDs.
pub struct IdentityReplayPolicy;

impl ReplayPolicy for IdentityReplayPolicy {
    fn map_identity(
        &mut self,
        process_id: ProfileProcessId,
        thread_id: NativeThreadId,
    ) -> Result<ReplayIdentity, ReplayError> {
        Ok(ReplayIdentity {
            process_id: process_id.as_i32(),
            thread_id: thread_id.as_u64(),
        })
    }
}

/// Decodes replay records and feeds prepared stacks to one collector.
pub struct ReplayDriver<'p, Progress: FnMut(u64)> {
    replay: PreparedReplay,
    progress: Option<&'p mut Progress>,
    pending_progress: u64,
    prepared: Vec<PreparedSample>,
    /// Prepared stack for each frame-index sequence of the current source;
    /// `None` marks a stack the collector filtered.
    stacks: FxHashMap<Box<[u32]>, Option<PreparedStackId>>,
}

impl<'p, Progress: FnMut(u64)> ReplayDriver<'p, Progress> {
    pub fn new(replay: PreparedReplay, progress: Option<&'p mut Progress>) -> Self {
        Self {
            replay,
            progress,
            pending_progress: 0,
            prepared: Vec::with_capacity(8),
            stacks: FxHashMap::default(),
        }
    }

    pub fn replay_mut(&mut self) -> &mut PreparedReplay {
        &mut self.replay
    }

    /// Return the replay for finalization.
    pub fn into_replay(mut self) -> PreparedReplay {
        self.flush_progress();
        self.replay
    }

    /// Replay every record from `cursor` under the supplied identity policy.
    ///
    /// Stack handles are keyed by indices into `frame_table`, so they are
    /// released once the source is exhausted. This also flushes every pending
    /// sample before the caller changes collector settings for the next source.
    pub fn run<P: ReplayPolicy>(
        &mut self,
        cursor: &mut ReplayCursor,
        frame_table: &[HybridFrame],
        policy: &mut P,
    ) -> Result<(), ReplayError> {
        while let Some(result) = cursor.next_record() {
            let record = result?;
            if self.stacks.len() >= STACK_CACHE_LIMIT {
                // Each record prepares at most one stack, and no sample of
                // this record has been prepared yet.
                self.release_stacks()?;
            }
            match record {
                ReplayRecordRef::Sample(sample) => {
                    let identity = policy.map_identity(sample.process_id, sample.thread_id)?;
                    if let Some(prepared) =
                        self.prepare_sample(policy, identity, sample.timestamp_us, sample.status)?
                    {
                        if let Some(stack) = self.prepare_stack(frame_table, sample.frames)? {
                            self.replay.collect_sample(stack, prepared)?;
                        }
                    }
                    self.advance_progress(1);
                }
                ReplayRecordRef::Repeat(run) => {
                    // A repeat record shares one stack across many timestamps.
                    // Prepare timestamps in bounded batches before the stack.
                    let identity = policy.map_identity(run.process_id, run.thread_id)?;
                    for entry in run.entries {
                        if let Some(prepared) =
                            self.prepare_sample(policy, identity, entry.timestamp_us, entry.status)?
                        {
                            self.prepared.push(prepared);
                            if self.prepared.len() >= REPEAT_PREPARE_LIMIT {
                                self.collect_prepared(frame_table, run.frames)?;
                            }
                        }
                    }
                    self.collect_prepared(frame_table, run.frames)?;
                    self.advance_progress(run.entries.len() as u64);
                }
            }
        }
        self.release_stacks()
    }

    fn release_stacks(&mut self) -> Result<(), ReplayError> {
        self.stacks.clear();
        self.replay.reset_stacks()?;
        Ok(())
    }

    /// Publish any progress held below the regular flush threshold.
    fn flush_progress(&mut self) {
        if self.pending_progress == 0 {
            return;
        }
        if let Some(progress) = self.progress.as_mut() {
            progress(self.pending_progress);
        }
        self.pending_progress = 0;
    }

    fn advance_progress(&mut self, count: u64) {
        self.pending_progress = self.pending_progress.saturating_add(count);
        if self.pending_progress >= REPLAY_PROGRESS_FLUSH_INTERVAL {
            self.flush_progress();
        }
    }

    fn prepare_sample<P: ReplayPolicy>(
        &mut self,
        policy: &mut P,
        identity: ReplayIdentity,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> Result<Option<PreparedSample>, ReplayError> {
        let prepared = self.replay.prepare_sample(
            identity.process_id,
            identity.thread_id,
            timestamp_us,
            status,
        )?;
        Ok(prepared.filter(|_| policy.retain_prepared_sample(identity)))
    }

    fn prepare_stack(
        &mut self,
        frame_table: &[HybridFrame],
        frames: &[u32],
    ) -> Result<Option<PreparedStackId>, ReplayError> {
        if let Some(&stack) = self.stacks.get(frames) {
            return Ok(stack);
        }
        let stack = self
            .replay
            .prepare_stack(&materialize_frame_list(frame_table, frames))?;
        self.stacks.insert(frames.into(), stack);
        Ok(stack)
    }

    fn collect_prepared(
        &mut self,
        frame_table: &[HybridFrame],
        frames: &[u32],
    ) -> Result<(), ReplayError> {
        if self.prepared.is_empty() {
            return Ok(());
        }
        let Some(stack) = self.prepare_stack(frame_table, frames)? else {
            // The collector filtered this stack, so its samples are dropped.
            self.prepared.clear();
            return Ok(());
        };
        for prepared in self.prepared.drain(..) {
            self.replay.collect_sample(stack, prepared)?;
        }
        Ok(())
    }
}

pub fn materialize_frame_list(frame_table: &[HybridFrame], frame_indices: &[u32]) -> FrameList {
    let mut python_frames = Vec::with_capacity(frame_indices.len());
    let mut hybrid_frames: Option<Vec<HybridFrame>> = None;

    // The wire format stores root-to-leaf flamegraph order. FrameList stores
    // leaf-to-root stack order and reverses it for flamegraph iteration.
    for &index in frame_indices.iter().rev() {
        // A corrupt index becomes a visible marker. Replay can then finish and
        // other valid stacks remain available to the output collector.
        let frame = frame_table
            .get(index as usize)
            .cloned()
            .unwrap_or_else(|| HybridFrame::Python(FrameInfo::synthetic("<?>")));
        match (&mut hybrid_frames, frame) {
            (None, HybridFrame::Python(frame)) => python_frames.push(frame),
            (None, frame @ HybridFrame::Native(_)) => {
                let mut frames = python_frames
                    .drain(..)
                    .map(HybridFrame::Python)
                    .collect::<Vec<_>>();
                frames.push(frame);
                hybrid_frames = Some(frames);
            }
            (Some(frames), frame) => frames.push(frame),
        }
    }

    match hybrid_frames {
        Some(frames) => FrameList::from_hybrid(frames),
        None => FrameList::owned(python_frames),
    }
}

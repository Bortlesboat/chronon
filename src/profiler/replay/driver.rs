use chronon_formats::collectors::binary_format::{
    LendingIterator, ProfileProcessId, ReplayCursor, ReplayRecordRef, StatusFlags,
};
use chronon_formats::collectors::{Collector, ReplaySampleInfo};
use chronon_unwind::{FrameInfo, FrameList};
use chronon_unwind::{HybridFrame, NativeFrame, NativeSymbol, NativeSymbolFlags, SourceLocation};
use chronon_unwind::{NativeThreadId, ThreadStatus};

use super::error::ReplayError;
use super::types::{ReplayFrame, ReplayNativeFrame};

pub(crate) const REPLAY_PREPARED_BATCH_LIMIT: usize = 4_096;
const REPLAY_PROGRESS_FLUSH_INTERVAL: u64 = 4_096;

pub(crate) fn statusflags_to_threadstatus(flags: StatusFlags) -> ThreadStatus {
    ThreadStatus::from_bits_truncate(flags.bits() as u32)
}

#[derive(Clone, Copy)]
pub(crate) struct ReplayIdentity {
    pub(crate) process_id: i32,
    pub(crate) thread_id: u64,
}

pub(crate) trait ReplayPolicy {
    fn map_identity(
        &mut self,
        process_id: ProfileProcessId,
        thread_id: NativeThreadId,
    ) -> Result<ReplayIdentity, ReplayError>;

    fn retain_prepared_sample(&mut self, _identity: ReplayIdentity) -> bool {
        true
    }
}

pub(crate) struct IdentityReplayPolicy;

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

pub(crate) struct ReplayDriver<'a, 'p, Progress: FnMut(u64)> {
    collector: &'a mut dyn Collector,
    progress: Option<&'p mut Progress>,
    pending_progress: u64,
    prepared: Vec<ReplaySampleInfo>,
    prepared_batch_limit: usize,
}

impl<'a, 'p, Progress: FnMut(u64)> ReplayDriver<'a, 'p, Progress> {
    pub(crate) fn new(
        collector: &'a mut dyn Collector,
        progress: Option<&'p mut Progress>,
        prepared_batch_limit: usize,
    ) -> Self {
        let prepared_batch_limit = prepared_batch_limit.max(1);
        Self {
            collector,
            progress,
            pending_progress: 0,
            prepared: Vec::with_capacity(prepared_batch_limit.min(8)),
            prepared_batch_limit,
        }
    }

    pub(crate) fn collector_mut(&mut self) -> &mut dyn Collector {
        self.collector
    }

    pub(crate) fn run<P: ReplayPolicy>(
        &mut self,
        cursor: &mut ReplayCursor,
        frame_table: &[ReplayFrame],
        policy: &mut P,
    ) -> Result<(), ReplayError> {
        let mut frame_materializer = ReplayFrameMaterializer::default();
        while let Some(result) = cursor.next() {
            let record = result?;
            match record {
                ReplayRecordRef::Sample(sample) => {
                    let identity = policy.map_identity(sample.process_id, sample.thread_id)?;
                    if let Some(info) =
                        self.prepare_sample(policy, identity, sample.timestamp_us, sample.status)?
                    {
                        let frame_list = frame_materializer.materialize(frame_table, sample.frames);
                        self.collector.replay_collect_prepared(
                            identity.process_id,
                            identity.thread_id,
                            frame_list,
                            &[info],
                        )?;
                    }
                    self.advance_progress(1);
                }
                ReplayRecordRef::Repeat(run) => {
                    let identity = policy.map_identity(run.process_id, run.thread_id)?;
                    self.prepared.clear();
                    for entry in run.entries {
                        if let Some(info) =
                            self.prepare_sample(policy, identity, entry.timestamp_us, entry.status)?
                        {
                            self.prepared.push(info);
                            if self.prepared.len() >= self.prepared_batch_limit {
                                self.flush_prepared(
                                    &mut frame_materializer,
                                    identity,
                                    frame_table,
                                    run.frames,
                                )?;
                            }
                        }
                    }
                    self.flush_prepared(
                        &mut frame_materializer,
                        identity,
                        frame_table,
                        run.frames,
                    )?;
                    self.advance_progress(run.entries.len() as u64);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn flush_progress(&mut self) {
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
        status_flags: StatusFlags,
    ) -> Result<Option<ReplaySampleInfo>, ReplayError> {
        let status = statusflags_to_threadstatus(status_flags);
        let needs_frames = self.collector.replay_prepare_sample(
            identity.process_id,
            identity.thread_id,
            timestamp_us,
            status,
        )?;
        Ok(
            (needs_frames && policy.retain_prepared_sample(identity)).then_some(ReplaySampleInfo {
                timestamp_us,
                status,
            }),
        )
    }

    fn flush_prepared(
        &mut self,
        frame_materializer: &mut ReplayFrameMaterializer,
        identity: ReplayIdentity,
        frame_table: &[ReplayFrame],
        frames: &[u32],
    ) -> Result<(), ReplayError> {
        if self.prepared.is_empty() {
            return Ok(());
        }
        let frame_list = frame_materializer.materialize(frame_table, frames);
        self.collector.replay_collect_prepared(
            identity.process_id,
            identity.thread_id,
            frame_list,
            &self.prepared,
        )?;
        self.prepared.clear();
        Ok(())
    }
}

/// Exact-key cache for the most recently materialized stack within one source.
#[derive(Default)]
struct ReplayFrameMaterializer {
    frame_indices: Vec<u32>,
    frame_list: FrameList,
    initialized: bool,
}

impl ReplayFrameMaterializer {
    fn materialize(&mut self, frame_table: &[ReplayFrame], frame_indices: &[u32]) -> &FrameList {
        if !self.initialized || self.frame_indices.as_slice() != frame_indices {
            self.frame_indices.clear();
            self.frame_indices.extend_from_slice(frame_indices);
            self.frame_list = materialize_frame_list(frame_table, frame_indices);
            self.initialized = true;
        }
        &self.frame_list
    }
}

pub(crate) fn materialize_frame_list(
    frame_table: &[ReplayFrame],
    frame_indices: &[u32],
) -> FrameList {
    let mut python_frames = Vec::with_capacity(frame_indices.len());
    let mut hybrid_frames: Option<Vec<HybridFrame>> = None;

    // The wire format stores root-to-leaf flamegraph order. FrameList stores
    // leaf-to-root stack order and reverses it for flamegraph iteration.
    for &index in frame_indices.iter().rev() {
        let frame = frame_table
            .get(index as usize)
            .cloned()
            .unwrap_or_else(|| ReplayFrame::Python(FrameInfo::synthetic("<?>")));
        match (&mut hybrid_frames, frame) {
            (None, ReplayFrame::Python(frame)) => python_frames.push(frame),
            (None, ReplayFrame::Native(frame)) => {
                let mut frames = python_frames
                    .drain(..)
                    .map(HybridFrame::Python)
                    .collect::<Vec<_>>();
                frames.push(native_frame(frame));
                hybrid_frames = Some(frames);
            }
            (Some(frames), ReplayFrame::Python(frame)) => frames.push(HybridFrame::Python(frame)),
            (Some(frames), ReplayFrame::Native(frame)) => frames.push(native_frame(frame)),
        }
    }

    match hybrid_frames {
        Some(frames) => FrameList::from_hybrid(frames),
        None => FrameList::owned(python_frames),
    }
}

fn native_frame(frame: ReplayNativeFrame) -> HybridFrame {
    let module = frame.file_or_module.clone();
    HybridFrame::Native(NativeFrame {
        pc: 0,
        resolution: chronon_unwind::NativeFrameResolution::Symbol(
            NativeSymbol::with_flags(
                frame.func_name,
                SourceLocation {
                    file: Some(frame.file_or_module),
                    line: frame.line,
                    column: frame.column,
                    ..Default::default()
                },
                module,
                0,
                NativeSymbolFlags::default(),
            )
            .into(),
        ),
        is_python_runtime: false,
        kind: frame.kind,
    })
}

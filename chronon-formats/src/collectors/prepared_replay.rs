use std::io;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

use chronon_process::{FrameList, ThreadStatus};

use super::thread_key::ThreadKey;
#[cfg(feature = "chrometrace")]
use super::ChrometraceCollector;
use super::{
    BinaryCollector, CaptureMetadata, Collector, GeckoCollector, ReplaySampleInfo,
    SpeedscopeCollector, StackCountCollector,
};

const PREPARED_BATCH_LIMIT: usize = 4_096;

static NEXT_REPLAY_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ReplayId(NonZeroU64);

impl ReplayId {
    fn fresh() -> Self {
        let id = NEXT_REPLAY_ID
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("prepared replay identity space exhausted");
        Self(NonZeroU64::new(id).expect("prepared replay identity space exhausted"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[doc(hidden)]
/// An opaque stack handle owned by the [`PreparedReplay`] that created it.
///
/// Handles must not be passed to a different `PreparedReplay` instance.
pub struct PreparedStackId {
    replay_id: ReplayId,
    index: u32,
}

impl PreparedStackId {
    fn from_len(replay_id: ReplayId, len: usize) -> Result<Self, PreparedReplayError> {
        let index = u32::try_from(len).map_err(|_| PreparedReplayError::StackTableOverflow)?;
        Ok(Self { replay_id, index })
    }

    fn index(self) -> usize {
        self.index as usize
    }
}

/// A sample accepted by a particular [`PreparedReplay`] instance.
#[derive(Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct PreparedSample {
    replay_id: ReplayId,
    thread: ThreadKey,
    info: ReplaySampleInfo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreparedBatchKey {
    thread: ThreadKey,
    stack: PreparedStackId,
}

/// Errors raised while preparing or collecting replay data.
#[derive(Debug, thiserror::Error)]
#[doc(hidden)]
#[non_exhaustive]
pub enum PreparedReplayError {
    #[error("prepared replay stack table exceeds u32::MAX")]
    StackTableOverflow,
    #[error("prepared stack handle belongs to a different replay")]
    ForeignStackHandle,
    #[error("prepared sample belongs to a different replay")]
    ForeignSample,
    #[error("invalid prepared stack handle {index}; replay has {len} stacks")]
    InvalidStackHandle { index: u32, len: usize },
    #[error("prepared replay strategy failed: {0}")]
    Strategy(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("{0}")]
    Collector(#[from] io::Error),
}

impl PreparedReplayError {
    pub(super) fn strategy(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Strategy(Box::new(error))
    }
}

pub(super) trait ReplayStrategy: Collector {
    type State: Default + 'static;
    type Stack: 'static;
    type Error: std::error::Error + Send + Sync + 'static;

    fn prepare_stack(
        &mut self,
        state: &mut Self::State,
        frame_list: &FrameList,
    ) -> Result<Option<Self::Stack>, Self::Error>;

    fn collect_stack(
        &mut self,
        state: &mut Self::State,
        process_id: i32,
        thread_id: u64,
        stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &[ReplaySampleInfo],
    ) -> Result<(), Self::Error>;
}

struct Adapter<C: ReplayStrategy> {
    replay_id: ReplayId,
    collector: C,
    state: C::State,
    stacks: Vec<C::Stack>,
    pending_key: Option<PreparedBatchKey>,
    pending_samples: Vec<ReplaySampleInfo>,
}

impl<C: ReplayStrategy> Adapter<C> {
    fn new(collector: C) -> Self {
        Self {
            replay_id: ReplayId::fresh(),
            collector,
            state: C::State::default(),
            stacks: Vec::new(),
            pending_key: None,
            pending_samples: Vec::with_capacity(8),
        }
    }
}

trait ErasedPreparedReplay {
    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata);

    fn prepare_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> Result<Option<PreparedSample>, PreparedReplayError>;

    fn prepare_stack(
        &mut self,
        frame_list: &FrameList,
    ) -> Result<Option<PreparedStackId>, PreparedReplayError>;

    fn collect_sample(
        &mut self,
        stack: PreparedStackId,
        sample: PreparedSample,
    ) -> Result<(), PreparedReplayError>;

    fn flush(&mut self) -> Result<(), PreparedReplayError>;

    fn sample_count(&self) -> u64;

    fn finish(self: Box<Self>) -> Result<(), PreparedReplayError>;
}

impl<C: ReplayStrategy> ErasedPreparedReplay for Adapter<C> {
    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.collector.set_capture_metadata(metadata);
    }

    fn prepare_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> Result<Option<PreparedSample>, PreparedReplayError> {
        let accepted =
            self.collector
                .replay_prepare_sample(process_id, thread_id, timestamp_us, status)?;
        Ok(accepted.then_some(PreparedSample {
            replay_id: self.replay_id,
            thread: ThreadKey::new(process_id, thread_id),
            info: ReplaySampleInfo {
                timestamp_us,
                status,
            },
        }))
    }

    fn prepare_stack(
        &mut self,
        frame_list: &FrameList,
    ) -> Result<Option<PreparedStackId>, PreparedReplayError> {
        let Some(stack) = self
            .collector
            .prepare_stack(&mut self.state, frame_list)
            .map_err(PreparedReplayError::strategy)?
        else {
            return Ok(None);
        };
        let id = PreparedStackId::from_len(self.replay_id, self.stacks.len())?;
        self.stacks.push(stack);
        Ok(Some(id))
    }

    fn collect_sample(
        &mut self,
        stack: PreparedStackId,
        sample: PreparedSample,
    ) -> Result<(), PreparedReplayError> {
        if stack.replay_id != self.replay_id {
            return Err(PreparedReplayError::ForeignStackHandle);
        }
        if sample.replay_id != self.replay_id {
            return Err(PreparedReplayError::ForeignSample);
        }
        if stack.index() >= self.stacks.len() {
            return Err(PreparedReplayError::InvalidStackHandle {
                index: stack.index,
                len: self.stacks.len(),
            });
        }
        let key = PreparedBatchKey {
            thread: sample.thread,
            stack,
        };
        if self.pending_key.is_some_and(|pending| pending != key) {
            self.flush()?;
        }
        self.pending_key = Some(key);
        self.pending_samples.push(sample.info);
        if self.pending_samples.len() >= PREPARED_BATCH_LIMIT {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), PreparedReplayError> {
        let Some(key) = self.pending_key else {
            return Ok(());
        };
        self.collector
            .collect_stack(
                &mut self.state,
                key.thread.process_id() as i32,
                key.thread.tid(),
                key.stack,
                &self.stacks[key.stack.index()],
                &self.pending_samples,
            )
            .map_err(PreparedReplayError::strategy)?;
        self.pending_key = None;
        self.pending_samples.clear();
        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.collector.sample_count()
    }

    fn finish(mut self: Box<Self>) -> Result<(), PreparedReplayError> {
        self.flush()?;
        let Self {
            collector,
            state,
            stacks,
            pending_samples,
            ..
        } = *self;
        // Finalization can allocate large serialization buffers.
        drop(pending_samples);
        drop(state);
        drop(stacks);
        Box::new(collector)
            .finish()
            .map_err(PreparedReplayError::from)
    }
}

/// A configured collector adapted for stable-stack replay.
///
/// Construction freezes collector configuration and keeps all replay-only
/// caches outside the ordinary collector type. Call [`Self::prepare_sample`]
/// for every logical sample before passing accepted samples to
/// [`Self::collect_sample`], preserving their order for each thread.
#[doc(hidden)]
pub struct PreparedReplay(Box<dyn ErasedPreparedReplay>);

impl PreparedReplay {
    fn new<C: ReplayStrategy + 'static>(collector: C) -> Self {
        Self(Box::new(Adapter::new(collector)))
    }

    /// Attach self-describing capture metadata to the wrapped collector.
    pub fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.0.set_capture_metadata(metadata);
    }

    /// Process metadata for one logical sample.
    ///
    /// Returns a token when the caller should collect a stack for the sample.
    ///
    /// # Errors
    ///
    /// Returns an error when the collector cannot update its metadata.
    #[inline]
    pub fn prepare_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> Result<Option<PreparedSample>, PreparedReplayError> {
        self.0
            .prepare_sample(process_id, thread_id, timestamp_us, status)
    }

    /// Convert a stack into a representation reusable by this replay.
    ///
    /// A `None` result means the stack was filtered and should not be collected.
    ///
    /// # Errors
    ///
    /// Returns an error when frames cannot be converted or interned.
    #[inline]
    pub fn prepare_stack(
        &mut self,
        frame_list: &FrameList,
    ) -> Result<Option<PreparedStackId>, PreparedReplayError> {
        self.0.prepare_stack(frame_list)
    }

    /// Queue an accepted sample, flushing on a different thread or stack and
    /// after 4,096 samples. Both handles must belong to this replay.
    #[inline]
    pub fn collect_sample(
        &mut self,
        stack: PreparedStackId,
        sample: PreparedSample,
    ) -> Result<(), PreparedReplayError> {
        self.0.collect_sample(stack, sample)
    }

    /// Record any pending samples before inspecting collection progress.
    #[inline]
    pub fn flush(&mut self) -> Result<(), PreparedReplayError> {
        self.0.flush()
    }

    #[must_use]
    #[inline]
    pub fn sample_count(&self) -> u64 {
        self.0.sample_count()
    }

    /// Flush pending samples, finish the wrapped collector, and write its output.
    ///
    /// # Errors
    ///
    /// Returns an error when pending samples or final output cannot be written.
    pub fn finish(self) -> Result<(), PreparedReplayError> {
        self.0.finish()
    }
}

macro_rules! impl_from_collector {
    ($($collector:ty),+ $(,)?) => {
        $(
            impl From<$collector> for PreparedReplay {
                fn from(collector: $collector) -> Self {
                    Self::new(collector)
                }
            }
        )+
    };
}

impl_from_collector!(
    BinaryCollector,
    GeckoCollector,
    SpeedscopeCollector,
    StackCountCollector,
);
#[cfg(feature = "chrometrace")]
impl_from_collector!(ChrometraceCollector);

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::FrameInfo;

    fn frame_list() -> FrameList {
        let mut frame = FrameInfo::synthetic("work");
        frame.file_name = "worker.py".into();
        frame.location.lineno = 12;
        FrameList::owned(vec![frame])
    }

    #[test]
    fn invalid_handle_returns_typed_error() {
        let mut replay = PreparedReplay::from(StackCountCollector::collapsed("unused.collapsed"));
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let invalid = PreparedStackId { index: 42, ..stack };
        let sample = replay
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let error = replay.collect_sample(invalid, sample).unwrap_err();

        assert!(matches!(
            error,
            PreparedReplayError::InvalidStackHandle { index: 42, len: 1 }
        ));
    }

    #[test]
    fn strategy_errors_preserve_their_source() {
        let error = PreparedReplayError::strategy(io::Error::other("strategy failed"));

        assert!(matches!(error, PreparedReplayError::Strategy(_)));
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn collector_errors_preserve_the_io_error_for_diagnostics() {
        let error = PreparedReplayError::from(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "output denied",
        ));
        let source = std::error::Error::source(&error).unwrap();
        let source = source.downcast_ref::<io::Error>().unwrap();
        assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn handles_and_samples_are_bound_to_their_replay() {
        let mut first = PreparedReplay::from(StackCountCollector::collapsed("unused.collapsed"));
        let mut second = PreparedReplay::from(StackCountCollector::collapsed("unused.collapsed"));
        let first_stack = first.prepare_stack(&frame_list()).unwrap().unwrap();
        let second_stack = second.prepare_stack(&frame_list()).unwrap().unwrap();
        let first_sample = first
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let second_sample = second
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();

        assert!(matches!(
            second.collect_sample(first_stack, second_sample),
            Err(PreparedReplayError::ForeignStackHandle)
        ));
        assert!(matches!(
            second.collect_sample(second_stack, first_sample),
            Err(PreparedReplayError::ForeignSample)
        ));
        second.flush().unwrap();
        assert_eq!(second.sample_count(), 0);
    }

    #[test]
    fn changing_groups_flushes_the_previous_batch() {
        for (process, thread, different_stack) in [(1, 4, false), (2, 2, false), (1, 2, true)] {
            let mut replay =
                PreparedReplay::from(StackCountCollector::collapsed("unused.collapsed"));
            let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
            let other_stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
            let first = replay
                .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
                .unwrap()
                .unwrap();
            replay.collect_sample(stack, first).unwrap();
            assert_eq!(replay.sample_count(), 0);

            let second = replay
                .prepare_sample(process, thread, 5, ThreadStatus::ON_CPU)
                .unwrap()
                .unwrap();
            replay
                .collect_sample(if different_stack { other_stack } else { stack }, second)
                .unwrap();
            assert_eq!(replay.sample_count(), 1);
            replay.flush().unwrap();
            replay.flush().unwrap();
            assert_eq!(replay.sample_count(), 2);
        }
    }

    #[test]
    fn collection_flushes_at_the_batch_limit_and_reuses_the_buffer() {
        let mut replay = PreparedReplay::from(StackCountCollector::collapsed("unused.collapsed"));
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        for timestamp in 0..PREPARED_BATCH_LIMIT as u64 {
            let sample = replay
                .prepare_sample(1, 2, timestamp, ThreadStatus::ON_CPU)
                .unwrap()
                .unwrap();
            replay.collect_sample(stack, sample).unwrap();
        }
        assert_eq!(replay.sample_count(), PREPARED_BATCH_LIMIT as u64);
        let sample = replay
            .prepare_sample(1, 2, 5_000, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        replay.collect_sample(stack, sample).unwrap();
        assert_eq!(replay.sample_count(), PREPARED_BATCH_LIMIT as u64);
        replay.flush().unwrap();
        assert_eq!(replay.sample_count(), PREPARED_BATCH_LIMIT as u64 + 1);
    }

    #[test]
    fn finish_flushes_pending_samples() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("pending.collapsed");
        let mut replay =
            PreparedReplay::from(StackCountCollector::collapsed(output.to_str().unwrap()));
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let sample = replay
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        replay.collect_sample(stack, sample).unwrap();
        replay.finish().unwrap();
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "work (worker.py:12) 1\n"
        );
    }

    #[test]
    fn preparing_without_samples_does_not_create_output() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("empty.collapsed");
        let mut replay =
            PreparedReplay::from(StackCountCollector::collapsed(output.to_str().unwrap()));

        replay.prepare_stack(&frame_list()).unwrap();
        assert!(replay
            .prepare_stack(&FrameList::owned(Vec::new()))
            .unwrap()
            .is_none());
        replay.finish().unwrap();

        assert!(!output.exists());
    }
}

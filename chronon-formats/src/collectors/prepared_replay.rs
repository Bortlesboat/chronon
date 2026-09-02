use std::io;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

use chronon_process::{FrameList, ThreadStatus};

use super::thread_key::ThreadKey;
#[cfg(feature = "chrometrace")]
use super::ChrometraceCollector;
#[cfg(feature = "flamegraph")]
use super::FlamegraphCollector;
use super::{
    BinaryCollector, CaptureMetadata, Collector, GeckoCollector, ReplaySampleInfo,
    SpeedscopeCollector, StackCollapseCollector,
};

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

/// A reusable buffer of accepted samples sharing one replay, thread, and stack.
#[derive(Debug)]
#[doc(hidden)]
pub struct PreparedSampleBatch {
    key: Option<PreparedBatchKey>,
    samples: Vec<ReplaySampleInfo>,
}

impl PreparedSampleBatch {
    /// Create an empty batch with space for at least `capacity` samples.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            key: None,
            samples: Vec::with_capacity(capacity),
        }
    }

    /// Add an accepted sample and its prepared stack to this batch.
    ///
    /// # Errors
    ///
    /// Returns an error when the stack and sample belong to different replays,
    /// or when they do not match the replay, process, thread, and stack already
    /// assigned to the batch. The error retains the sample and stack.
    pub fn push(
        &mut self,
        stack: PreparedStackId,
        sample: PreparedSample,
    ) -> Result<(), PreparedSampleBatchPushError> {
        if stack.replay_id != sample.replay_id {
            return Err(PreparedSampleBatchPushError::ForeignStack { stack, sample });
        }
        let key = PreparedBatchKey {
            thread: sample.thread,
            stack,
        };
        match self.key {
            None => self.key = Some(key),
            Some(current) if current.stack.replay_id != key.stack.replay_id => {
                return Err(PreparedSampleBatchPushError::ForeignSample { stack, sample });
            }
            Some(current) if current.thread != key.thread || current.stack != key.stack => {
                return Err(PreparedSampleBatchPushError::MixedSampleGroups { stack, sample });
            }
            Some(_) => {}
        }
        self.samples.push(sample.info);
        Ok(())
    }

    /// Return the number of accepted samples in the batch.
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Return whether the batch contains no accepted samples.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    fn clear(&mut self) {
        self.key = None;
        self.samples.clear();
    }
}

/// An accepted sample that did not belong in the target batch.
#[derive(Debug, thiserror::Error)]
#[doc(hidden)]
#[non_exhaustive]
pub enum PreparedSampleBatchPushError {
    #[error("prepared stack and sample belong to different replays")]
    ForeignStack {
        stack: PreparedStackId,
        sample: PreparedSample,
    },
    #[error("prepared sample belongs to a different replay")]
    ForeignSample {
        stack: PreparedStackId,
        sample: PreparedSample,
    },
    #[error("prepared sample belongs to a different process, thread, or stack")]
    MixedSampleGroups {
        stack: PreparedStackId,
        sample: PreparedSample,
    },
}

impl PreparedSampleBatchPushError {
    /// Return whether the sample can be retried after collecting the current batch.
    #[must_use]
    pub fn is_mixed_group(&self) -> bool {
        matches!(self, Self::MixedSampleGroups { .. })
    }

    /// Recover the stack and sample that did not fit in the batch.
    #[must_use]
    pub fn into_parts(self) -> (PreparedStackId, PreparedSample) {
        match self {
            Self::ForeignStack { stack, sample }
            | Self::ForeignSample { stack, sample }
            | Self::MixedSampleGroups { stack, sample } => (stack, sample),
        }
    }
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
    #[error("invalid prepared stack handle {index}; replay has {len} stacks")]
    InvalidStackHandle { index: u32, len: usize },
    #[error("prepared replay strategy failed: {0}")]
    Strategy(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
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
}

impl<C: ReplayStrategy> Adapter<C> {
    fn new(collector: C) -> Self {
        Self {
            replay_id: ReplayId::fresh(),
            collector,
            state: C::State::default(),
            stacks: Vec::new(),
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

    fn collect_batch(
        &mut self,
        samples: &mut PreparedSampleBatch,
    ) -> Result<(), PreparedReplayError>;

    fn sample_count(&self) -> u64;

    fn finish(self: Box<Self>, output: &str) -> io::Result<()>;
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

    fn collect_batch(
        &mut self,
        samples: &mut PreparedSampleBatch,
    ) -> Result<(), PreparedReplayError> {
        let Some(key) = samples.key else {
            return Ok(());
        };
        if key.stack.replay_id != self.replay_id {
            return Err(PreparedReplayError::ForeignStackHandle);
        }
        let stack =
            self.stacks
                .get(key.stack.index())
                .ok_or(PreparedReplayError::InvalidStackHandle {
                    index: key.stack.index,
                    len: self.stacks.len(),
                })?;
        self.collector
            .collect_stack(
                &mut self.state,
                key.thread.process_id() as i32,
                key.thread.tid(),
                key.stack,
                stack,
                &samples.samples,
            )
            .map_err(PreparedReplayError::strategy)?;
        samples.clear();
        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.collector.sample_count()
    }

    fn finish(self: Box<Self>, output: &str) -> io::Result<()> {
        let Self {
            collector,
            state,
            stacks,
            ..
        } = *self;
        // Finalization can allocate large serialization buffers.
        drop(state);
        drop(stacks);
        Box::new(collector).finish(output)
    }
}

/// A configured collector adapted for stable-stack replay.
///
/// Construction freezes collector configuration and keeps all replay-only
/// caches outside the ordinary collector type. Call [`Self::prepare_sample`]
/// for every logical sample before passing accepted samples to
/// [`Self::collect_batch`], preserving their order for each thread.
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

    /// Collect one batch of samples and their previously prepared stack.
    ///
    /// The batch ensures that every sample was accepted by this replay and
    /// belongs to the same process, thread, and stack. A successful call
    /// empties the batch so its allocation can be reused.
    ///
    /// # Errors
    ///
    /// Returns an error for a foreign or invalid handle or sample batch, or
    /// when the collector cannot record the samples.
    #[inline]
    pub fn collect_batch(
        &mut self,
        samples: &mut PreparedSampleBatch,
    ) -> Result<(), PreparedReplayError> {
        self.0.collect_batch(samples)
    }

    #[must_use]
    #[inline]
    pub fn sample_count(&self) -> u64 {
        self.0.sample_count()
    }

    /// Finish the wrapped collector and write its output.
    ///
    /// # Errors
    ///
    /// Returns an error when final output cannot be written.
    pub fn finish(self, output: &str) -> io::Result<()> {
        self.0.finish(output)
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
    StackCollapseCollector,
);
#[cfg(feature = "chrometrace")]
impl_from_collector!(ChrometraceCollector);
#[cfg(feature = "flamegraph")]
impl_from_collector!(FlamegraphCollector);

macro_rules! impl_count_replay_strategy {
    ($collector:ty) => {
        impl $crate::collectors::prepared_replay::ReplayStrategy for $collector {
            type State = ();
            type Stack = $crate::collectors::stacks::StackCountHandle;
            type Error = std::io::Error;

            fn prepare_stack(
                &mut self,
                _state: &mut Self::State,
                frame_list: &chronon_process::FrameList,
            ) -> std::io::Result<Option<Self::Stack>> {
                Ok(self.stack_counts.prepare_frame_list(
                    frame_list,
                    self.filters,
                    self.opcode_labels.as_deref(),
                ))
            }

            fn collect_stack(
                &mut self,
                _state: &mut Self::State,
                _process_id: i32,
                _thread_id: u64,
                _stack_id: $crate::collectors::PreparedStackId,
                stack: &Self::Stack,
                samples: &[$crate::collectors::ReplaySampleInfo],
            ) -> std::io::Result<()> {
                let count = samples.len() as u64;
                self.stack_counts.record_prepared_count(*stack, count);
                Ok(())
            }
        }
    };
}
pub(super) use impl_count_replay_strategy;

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::{FrameInfo, LocationInfo};

    fn frame_list() -> FrameList {
        FrameList::owned(vec![FrameInfo {
            file_name: "worker.py".into(),
            location: LocationInfo {
                lineno: 12,
                end_lineno: 12,
                column: 0,
                end_column: 0,
            },
            func_name: "work".into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }])
    }

    #[test]
    fn invalid_handle_returns_typed_error() {
        let mut replay = PreparedReplay::from(StackCollapseCollector::new());
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let invalid = PreparedStackId { index: 42, ..stack };
        let sample = replay
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let mut samples = PreparedSampleBatch::with_capacity(1);
        samples.push(invalid, sample).unwrap();
        let error = replay.collect_batch(&mut samples).unwrap_err();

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
    fn handles_and_samples_are_bound_to_their_replay() {
        let mut first = PreparedReplay::from(StackCollapseCollector::new());
        let mut second = PreparedReplay::from(StackCollapseCollector::new());
        let first_stack = first.prepare_stack(&frame_list()).unwrap().unwrap();
        let first_sample = first
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let second_sample = second
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let mut second_batch = PreparedSampleBatch::with_capacity(1);
        let error = second_batch.push(first_stack, second_sample).unwrap_err();
        assert!(matches!(
            &error,
            PreparedSampleBatchPushError::ForeignStack { .. }
        ));
        assert!(!error.is_mixed_group());
        let (returned_stack, _) = error.into_parts();
        assert_eq!(returned_stack, first_stack);

        let mut first_batch = PreparedSampleBatch::with_capacity(1);
        first_batch.push(first_stack, first_sample).unwrap();
        let second_stack = second.prepare_stack(&frame_list()).unwrap().unwrap();
        let second_sample = second
            .prepare_sample(1, 2, 4, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let error = first_batch.push(second_stack, second_sample).unwrap_err();
        assert!(matches!(
            &error,
            PreparedSampleBatchPushError::ForeignSample { .. }
        ));
        assert!(!error.is_mixed_group());
        let (returned_stack, _) = error.into_parts();
        assert_eq!(returned_stack, second_stack);
        assert!(matches!(
            second.collect_batch(&mut first_batch),
            Err(PreparedReplayError::ForeignStackHandle)
        ));
    }

    #[test]
    fn a_batch_rejects_mixed_threads() {
        let mut replay = PreparedReplay::from(StackCollapseCollector::new());
        let first = replay
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let second = replay
            .prepare_sample(1, 4, 5, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let mut batch = PreparedSampleBatch::with_capacity(2);
        batch.push(stack, first).unwrap();

        let error = batch.push(stack, second).unwrap_err();
        assert!(matches!(
            &error,
            PreparedSampleBatchPushError::MixedSampleGroups { .. }
        ));
        assert!(error.is_mixed_group());

        let mut other_batch = PreparedSampleBatch::with_capacity(1);
        let (stack, sample) = error.into_parts();
        other_batch.push(stack, sample).unwrap();
    }

    #[test]
    fn successful_collection_reuses_batch_for_another_thread() {
        let mut replay = PreparedReplay::from(StackCollapseCollector::new());
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let mut batch = PreparedSampleBatch::with_capacity(1);

        let first = replay
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        batch.push(stack, first).unwrap();
        assert_eq!(batch.len(), 1);
        replay.collect_batch(&mut batch).unwrap();
        assert!(batch.is_empty());
        replay.collect_batch(&mut batch).unwrap();

        let second = replay
            .prepare_sample(1, 4, 5, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        batch.push(stack, second).unwrap();
        replay.collect_batch(&mut batch).unwrap();

        assert!(batch.is_empty());
        assert_eq!(replay.sample_count(), 2);
    }

    #[test]
    fn preparing_without_samples_does_not_create_output() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("empty.collapsed");
        let mut replay = PreparedReplay::from(StackCollapseCollector::new());

        replay.prepare_stack(&frame_list()).unwrap();
        assert!(replay
            .prepare_stack(&FrameList::owned(Vec::new()))
            .unwrap()
            .is_none());
        replay.finish(output.to_str().unwrap()).unwrap();

        assert!(!output.exists());
    }
}

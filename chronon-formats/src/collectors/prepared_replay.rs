use std::io;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

use chronon_unwind::{FrameList, ThreadStatus};

use super::{
    BinaryCollector, ChrometraceCollector, Collector, FlamegraphCollector, GeckoCollector,
    ReplaySampleInfo, SpeedscopeCollector, StackCollapseCollector,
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
    process_id: i32,
    thread_id: u64,
    info: ReplaySampleInfo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreparedThread {
    replay_id: ReplayId,
    process_id: i32,
    thread_id: u64,
}

/// A reusable buffer of accepted samples from one replay thread.
#[derive(Debug)]
#[doc(hidden)]
pub struct PreparedSampleBatch {
    thread: Option<PreparedThread>,
    samples: Vec<ReplaySampleInfo>,
}

impl PreparedSampleBatch {
    /// Create an empty batch with space for at least `capacity` samples.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            thread: None,
            samples: Vec::with_capacity(capacity),
        }
    }

    /// Add an accepted sample to this batch.
    ///
    /// # Errors
    ///
    /// Returns an error when the sample belongs to a different replay, process,
    /// or thread than samples already in the batch. The error retains ownership
    /// of the sample so it can be moved into the correct batch.
    pub fn push(&mut self, sample: PreparedSample) -> Result<(), PreparedSampleBatchPushError> {
        let thread = PreparedThread {
            replay_id: sample.replay_id,
            process_id: sample.process_id,
            thread_id: sample.thread_id,
        };
        match self.thread {
            None => self.thread = Some(thread),
            Some(current) if current.replay_id != thread.replay_id => {
                return Err(PreparedSampleBatchPushError::ForeignSample(sample));
            }
            Some(current)
                if current.process_id != thread.process_id
                    || current.thread_id != thread.thread_id =>
            {
                return Err(PreparedSampleBatchPushError::MixedSampleThreads(sample));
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
        self.thread = None;
        self.samples.clear();
    }
}

/// An accepted sample that did not belong in the target batch.
#[derive(Debug, thiserror::Error)]
#[doc(hidden)]
#[non_exhaustive]
pub enum PreparedSampleBatchPushError {
    #[error("prepared sample belongs to a different replay")]
    ForeignSample(PreparedSample),
    #[error("prepared sample belongs to a different process or thread")]
    MixedSampleThreads(PreparedSample),
}

impl PreparedSampleBatchPushError {
    /// Recover the accepted sample that did not fit in the batch.
    #[must_use]
    pub fn into_sample(self) -> PreparedSample {
        match self {
            Self::ForeignSample(sample) | Self::MixedSampleThreads(sample) => sample,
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
    #[error("prepared sample belongs to a different replay")]
    ForeignSample,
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

    fn collect_stack(
        &mut self,
        stack: PreparedStackId,
        samples: &mut PreparedSampleBatch,
    ) -> Result<(), PreparedReplayError>;

    fn sample_count(&self) -> u64;

    fn finish(self: Box<Self>, output: &str) -> io::Result<()>;
}

impl<C: ReplayStrategy> ErasedPreparedReplay for Adapter<C> {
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
            process_id,
            thread_id,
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

    fn collect_stack(
        &mut self,
        stack_id: PreparedStackId,
        samples: &mut PreparedSampleBatch,
    ) -> Result<(), PreparedReplayError> {
        if stack_id.replay_id != self.replay_id {
            return Err(PreparedReplayError::ForeignStackHandle);
        }
        let stack =
            self.stacks
                .get(stack_id.index())
                .ok_or(PreparedReplayError::InvalidStackHandle {
                    index: stack_id.index,
                    len: self.stacks.len(),
                })?;
        let Some(thread) = samples.thread else {
            return Ok(());
        };
        if thread.replay_id != self.replay_id {
            return Err(PreparedReplayError::ForeignSample);
        }
        self.collector
            .collect_stack(
                &mut self.state,
                thread.process_id,
                thread.thread_id,
                stack_id,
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
/// [`Self::collect_stack`], preserving their order for each thread.
#[doc(hidden)]
pub struct PreparedReplay(Box<dyn ErasedPreparedReplay>);

impl PreparedReplay {
    fn new<C: ReplayStrategy + 'static>(collector: C) -> Self {
        Self(Box::new(Adapter::new(collector)))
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

    /// Collect samples using a stack previously prepared by this instance.
    ///
    /// The batch ensures that every sample was accepted by this replay and
    /// belongs to the same process and thread. A successful call empties the
    /// batch so its allocation can be reused.
    ///
    /// # Errors
    ///
    /// Returns an error for a foreign or invalid handle or sample batch, or
    /// when the collector cannot record the samples.
    #[inline]
    pub fn collect_stack(
        &mut self,
        stack: PreparedStackId,
        samples: &mut PreparedSampleBatch,
    ) -> Result<(), PreparedReplayError> {
        self.0.collect_stack(stack, samples)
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
    ChrometraceCollector,
    FlamegraphCollector,
    GeckoCollector,
    SpeedscopeCollector,
    StackCollapseCollector,
);

macro_rules! impl_count_replay_strategy {
    ($collector:ty) => {
        impl $crate::collectors::prepared_replay::ReplayStrategy for $collector {
            type State = ();
            type Stack = $crate::collectors::stacks::StackCountHandle;
            type Error = std::io::Error;

            fn prepare_stack(
                &mut self,
                _state: &mut Self::State,
                frame_list: &chronon_unwind::FrameList,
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
    use chronon_unwind::{FrameInfo, LocationInfo};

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
            is_entry: false,
            basename_start: 0,
        }])
    }

    #[test]
    fn invalid_handle_returns_typed_error() {
        let mut replay = PreparedReplay::from(StackCollapseCollector::new());
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let invalid = PreparedStackId { index: 42, ..stack };
        let mut samples = PreparedSampleBatch::with_capacity(0);
        let error = replay.collect_stack(invalid, &mut samples).unwrap_err();

        assert!(matches!(
            error,
            PreparedReplayError::InvalidStackHandle { index: 42, len: 1 }
        ));
    }

    #[test]
    fn handles_and_samples_are_bound_to_their_replay() {
        let mut first = PreparedReplay::from(StackCollapseCollector::new());
        let mut second = PreparedReplay::from(StackCollapseCollector::new());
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
        let mut second_batch = PreparedSampleBatch::with_capacity(1);
        second_batch.push(second_sample).unwrap();

        assert!(matches!(
            second.collect_stack(first_stack, &mut second_batch),
            Err(PreparedReplayError::ForeignStackHandle)
        ));
        let mut first_batch = PreparedSampleBatch::with_capacity(1);
        first_batch.push(first_sample).unwrap();
        assert!(matches!(
            second.collect_stack(second_stack, &mut first_batch),
            Err(PreparedReplayError::ForeignSample)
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
        let mut batch = PreparedSampleBatch::with_capacity(2);
        batch.push(first).unwrap();

        let error = batch.push(second).unwrap_err();
        assert!(matches!(
            &error,
            PreparedSampleBatchPushError::MixedSampleThreads(_)
        ));

        let mut other_batch = PreparedSampleBatch::with_capacity(1);
        other_batch.push(error.into_sample()).unwrap();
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
        batch.push(first).unwrap();
        replay.collect_stack(stack, &mut batch).unwrap();
        assert!(batch.is_empty());

        let second = replay
            .prepare_sample(1, 4, 5, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        batch.push(second).unwrap();
        replay.collect_stack(stack, &mut batch).unwrap();

        assert!(batch.is_empty());
        assert_eq!(replay.sample_count(), 2);
    }

    #[test]
    fn preparing_without_samples_does_not_create_output() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("empty.collapsed");
        let mut replay = PreparedReplay::from(StackCollapseCollector::new());

        replay.prepare_stack(&frame_list()).unwrap();
        replay.finish(output.to_str().unwrap()).unwrap();

        assert!(!output.exists());
    }
}

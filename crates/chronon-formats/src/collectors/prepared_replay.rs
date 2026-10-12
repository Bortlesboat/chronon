use std::io;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

use chronon_model::{FrameList, ThreadStatus};

use super::thread_key::ThreadKey;
#[cfg(feature = "chrometrace")]
use super::ChrometraceCollector;
#[cfg(feature = "pprof")]
use super::PprofCollector;
use super::{
    visit_all, BinaryCollector, CaptureMetadata, Collector, GeckoCollector, OpcodeLabels,
    ReplaySampleInfo, SpeedscopeCollector, StackCountCollector,
};

const PREPARED_BATCH_LIMIT: usize = 4_096;

static NEXT_REPLAY_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ReplayId(NonZeroU64);

impl ReplayId {
    fn fresh(next: &AtomicU64) -> Result<Self, PreparedReplayError> {
        let id = next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| PreparedReplayError::IdentityExhausted)?;
        NonZeroU64::new(id)
            .map(Self)
            .ok_or(PreparedReplayError::IdentityExhausted)
    }
}

#[derive(Default)]
struct ReplayEpoch(Option<ReplayId>);

impl ReplayEpoch {
    fn id(&mut self) -> Result<ReplayId, PreparedReplayError> {
        if let Some(id) = self.0 {
            return Ok(id);
        }
        let id = ReplayId::fresh(&NEXT_REPLAY_ID)?;
        self.0 = Some(id);
        Ok(id)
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
    #[error("prepared replay identity space exhausted")]
    IdentityExhausted,
    #[error("prepared replay stack table exceeds u32::MAX")]
    StackTableOverflow,
    #[error("prepared stack handle belongs to a different replay")]
    ForeignStackHandle,
    #[error("prepared sample belongs to a different replay")]
    ForeignSample,
    #[error("invalid prepared stack handle {index}; replay has {len} stacks")]
    InvalidStackHandle { index: u32, len: usize },
    #[error("prepared replay strategy failed: {0}")]
    Strategy(#[source] StrategyError),
    #[error("{0}")]
    Collector(#[from] io::Error),
}

impl From<PreparedReplayError> for io::Error {
    /// Recover the error a collector reports through its `Collector` methods.
    ///
    /// Strategy errors are converted the way the collector's own `io::Error`
    /// conversion does, without the prepared-replay prefix.
    fn from(error: PreparedReplayError) -> Self {
        match error {
            PreparedReplayError::Collector(error) => error,
            PreparedReplayError::Strategy(error) => error.0.into_io_error(),
            error => Self::other(error),
        }
    }
}

impl PreparedReplayError {
    pub(super) fn strategy(
        error: impl std::error::Error + Send + Sync + Into<io::Error> + 'static,
    ) -> Self {
        Self::Strategy(StrategyError(Box::new(error)))
    }
}

/// A [`ReplayStrategy`] error, kept with its collector's `io::Error` conversion.
///
/// It dereferences to the strategy's own error, so it displays, debugs and
/// reports its source exactly as that error does.
#[doc(hidden)]
pub struct StrategyError(Box<dyn IntoIoError>);

trait IntoIoError: std::error::Error + Send + Sync + 'static {
    fn into_io_error(self: Box<Self>) -> io::Error;
}

impl<E> IntoIoError for E
where
    E: std::error::Error + Send + Sync + Into<io::Error> + 'static,
{
    fn into_io_error(self: Box<Self>) -> io::Error {
        (*self).into()
    }
}

impl std::ops::Deref for StrategyError {
    type Target = dyn std::error::Error + Send + Sync + 'static;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl std::fmt::Debug for StrategyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl std::fmt::Display for StrategyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&**self, f)
    }
}

/// Pending samples, stored in the form required by one replay strategy.
pub(super) trait ReplayBatch {
    fn new() -> Self;
    fn push(&mut self, sample: ReplaySampleInfo);
    fn len(&self) -> usize;
    fn clear(&mut self);
}

impl ReplayBatch for Vec<ReplaySampleInfo> {
    fn new() -> Self {
        Vec::with_capacity(8)
    }

    fn push(&mut self, sample: ReplaySampleInfo) {
        Vec::push(self, sample);
    }

    fn len(&self) -> usize {
        Vec::len(self)
    }

    fn clear(&mut self) {
        Vec::clear(self);
    }
}

/// Defines how a collector prepares reusable stacks and consumes sample groups.
///
/// `PreparedReplay` owns the stack handles and batching protocol. Implementors
/// provide only the representation and state needed by one collector.
pub(super) trait ReplayStrategy: Collector {
    /// Collector state that is meaningful only while replaying.
    type State: Default + 'static;
    /// Collector-specific representation of a prepared stack.
    type Stack: 'static;
    /// Sample data retained until the adapter flushes the current group.
    type Batch: ReplayBatch + 'static;
    /// Error returned while preparing or collecting a stack.
    type Error: std::error::Error + Send + Sync + Into<io::Error> + 'static;

    /// Observe one logical sample before its stack is prepared or collected.
    ///
    /// Return `Ok(false)` when the sample updated only metadata and needs no
    /// stack.
    fn prepare_sample(
        &mut self,
        _process_id: i32,
        _thread_id: u64,
        _timestamp_us: u64,
        _status: ThreadStatus,
    ) -> io::Result<bool> {
        Ok(true)
    }

    /// Prepare a stack for reuse across any number of compatible samples.
    ///
    /// Return `None` when this collector filters the stack.
    fn prepare_stack(
        &mut self,
        state: &mut Self::State,
        frame_list: &FrameList,
    ) -> Result<Option<Self::Stack>, Self::Error>;

    /// Collect an ordered group of samples that share one thread and stack.
    fn collect_stack(
        &mut self,
        state: &mut Self::State,
        process_id: i32,
        thread_id: u64,
        stack_id: PreparedStackId,
        stack: &Self::Stack,
        samples: &Self::Batch,
    ) -> Result<(), Self::Error>;

    /// Release state tied to prepared stack handles.
    fn reset_state(&mut self, state: &mut Self::State) {
        *state = Self::State::default();
    }

    /// Return this collector's local-output count, if it writes local output.
    fn local_sample_count(&self) -> Option<u64> {
        Some(self.sample_count())
    }
}

struct Adapter<C: ReplayStrategy> {
    replay_id: ReplayEpoch,
    collector: C,
    state: C::State,
    stacks: Vec<C::Stack>,
    pending_key: Option<PreparedBatchKey>,
    pending_samples: C::Batch,
}

impl<C: ReplayStrategy> Adapter<C> {
    fn new(collector: C) -> Self {
        Self {
            replay_id: ReplayEpoch::default(),
            collector,
            state: C::State::default(),
            stacks: Vec::new(),
            pending_key: None,
            pending_samples: C::Batch::new(),
        }
    }
}

/// Object-safe prepared replay operations used by multiplex collectors.
trait ErasedPreparedReplay {
    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata);

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>);

    fn set_thread_name(
        &mut self,
        pid: i32,
        tid: u64,
        name: &str,
    ) -> Result<(), PreparedReplayError>;

    /// Apply the collector's sample filter and bind accepted data to this replay.
    fn prepare_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> Result<Option<PreparedSample>, PreparedReplayError>;

    /// Prepare a stack and return a handle scoped to this replay generation.
    fn prepare_stack(
        &mut self,
        frame_list: &FrameList,
    ) -> Result<Option<PreparedStackId>, PreparedReplayError>;

    /// Queue one compatible sample, flushing when its batch key changes.
    fn collect_sample(
        &mut self,
        stack: PreparedStackId,
        sample: PreparedSample,
    ) -> Result<(), PreparedReplayError>;

    /// Send the pending batch to the replay strategy.
    fn flush(&mut self) -> Result<(), PreparedReplayError>;

    /// Flush pending samples and invalidate all prepared stack handles.
    fn reset_stacks(&mut self) -> Result<(), PreparedReplayError>;

    fn sample_count(&self) -> u64;

    fn local_sample_count(&self) -> Option<u64>;

    /// Flush pending samples and consume the collector to finish its output.
    fn finish(self: Box<Self>) -> Result<(), PreparedReplayError>;
}

impl<C: ReplayStrategy> ErasedPreparedReplay for Adapter<C> {
    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.collector.set_capture_metadata(metadata);
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.collector.set_opcode_labels(opcode_labels);
    }

    fn set_thread_name(
        &mut self,
        pid: i32,
        tid: u64,
        name: &str,
    ) -> Result<(), PreparedReplayError> {
        self.collector
            .set_thread_name(pid, tid, name)
            .map_err(PreparedReplayError::Collector)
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
                .prepare_sample(process_id, thread_id, timestamp_us, status)?;
        if !accepted {
            return Ok(None);
        }
        Ok(Some(PreparedSample {
            replay_id: self.replay_id.id()?,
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
        let id = PreparedStackId::from_len(self.replay_id.id()?, self.stacks.len())?;
        self.stacks.push(stack);
        Ok(Some(id))
    }

    fn collect_sample(
        &mut self,
        stack: PreparedStackId,
        sample: PreparedSample,
    ) -> Result<(), PreparedReplayError> {
        if Some(stack.replay_id) != self.replay_id.0 {
            return Err(PreparedReplayError::ForeignStackHandle);
        }
        if Some(sample.replay_id) != self.replay_id.0 {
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
        // Clear the batch only after the strategy accepts it. On error, keep
        // the batch in place. Retry safety depends on the strategy.
        self.pending_key = None;
        self.pending_samples.clear();
        Ok(())
    }

    fn reset_stacks(&mut self) -> Result<(), PreparedReplayError> {
        self.flush()?;
        self.replay_id = ReplayEpoch::default();
        self.collector.reset_state(&mut self.state);
        self.stacks.clear();
        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.collector.sample_count()
    }

    fn local_sample_count(&self) -> Option<u64> {
        self.collector.local_sample_count()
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

struct MultiplexChild {
    replay: PreparedReplay,
    // Indexed by multiplex stack id; every child keeps this table aligned.
    stacks: Vec<Option<PreparedStackId>>,
}

struct MultiplexPreparedReplay {
    replay_id: ReplayEpoch,
    children: Vec<MultiplexChild>,
    pending_key: Option<PreparedBatchKey>,
    pending_samples: Vec<ReplaySampleInfo>,
}

impl MultiplexPreparedReplay {
    fn new(replays: Vec<PreparedReplay>) -> Self {
        Self {
            replay_id: ReplayEpoch::default(),
            children: replays
                .into_iter()
                .map(|replay| MultiplexChild {
                    replay,
                    stacks: Vec::new(),
                })
                .collect(),
            pending_key: None,
            pending_samples: Vec::with_capacity(8),
        }
    }

    fn collect_child(
        child: &mut MultiplexChild,
        stack_id: PreparedStackId,
        thread: ThreadKey,
        samples: &[ReplaySampleInfo],
    ) -> Result<(), PreparedReplayError> {
        let stack = child.stacks.get(stack_id.index()).copied().ok_or(
            PreparedReplayError::InvalidStackHandle {
                index: stack_id.index,
                len: child.stacks.len(),
            },
        )?;
        for sample in samples {
            let prepared = child.replay.prepare_sample(
                thread.process_id() as i32,
                thread.tid(),
                sample.timestamp_us,
                sample.status,
            )?;
            if let (Some(stack), Some(prepared)) = (stack, prepared) {
                child.replay.collect_sample(stack, prepared)?;
            }
        }
        child.replay.flush()
    }
}

impl ErasedPreparedReplay for MultiplexPreparedReplay {
    fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        for child in &mut self.children {
            child.replay.set_capture_metadata(metadata);
        }
    }

    fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        for child in &mut self.children {
            child.replay.set_opcode_labels(opcode_labels.clone());
        }
    }

    fn set_thread_name(
        &mut self,
        pid: i32,
        tid: u64,
        name: &str,
    ) -> Result<(), PreparedReplayError> {
        for child in &mut self.children {
            child.replay.set_thread_name(pid, tid, name)?;
        }
        Ok(())
    }

    fn prepare_sample(
        &mut self,
        process_id: i32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
    ) -> Result<Option<PreparedSample>, PreparedReplayError> {
        Ok(Some(PreparedSample {
            replay_id: self.replay_id.id()?,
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
        let stack_count = self.children[0].stacks.len();
        let id = PreparedStackId::from_len(self.replay_id.id()?, stack_count)?;
        for index in 0..self.children.len() {
            let stack = self.children[index].replay.prepare_stack(frame_list);
            let stack = match stack {
                Ok(stack) => stack,
                Err(error) => {
                    // Restore table alignment when a later child fails.
                    for child in &mut self.children[..index] {
                        child.stacks.truncate(stack_count);
                    }
                    return Err(error);
                }
            };
            self.children[index].stacks.push(stack);
        }
        Ok(Some(id))
    }

    fn collect_sample(
        &mut self,
        stack: PreparedStackId,
        sample: PreparedSample,
    ) -> Result<(), PreparedReplayError> {
        if Some(stack.replay_id) != self.replay_id.0 {
            return Err(PreparedReplayError::ForeignStackHandle);
        }
        if Some(sample.replay_id) != self.replay_id.0 {
            return Err(PreparedReplayError::ForeignSample);
        }
        if stack.index() >= self.children[0].stacks.len() {
            return Err(PreparedReplayError::InvalidStackHandle {
                index: stack.index,
                len: self.children[0].stacks.len(),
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
        // Some children may already have accepted this batch when another
        // fails. Retrying a multiplex flush can therefore duplicate their data.
        visit_all(&mut self.children, |child| {
            Self::collect_child(child, key.stack, key.thread, &self.pending_samples)
        })?;
        self.pending_key = None;
        self.pending_samples.clear();
        Ok(())
    }

    fn reset_stacks(&mut self) -> Result<(), PreparedReplayError> {
        self.flush()?;
        for child in &mut self.children {
            child.replay.reset_stacks()?;
            child.stacks.clear();
        }
        self.replay_id = ReplayEpoch::default();
        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.children
            .iter()
            .map(|child| child.replay.sample_count())
            .max()
            .unwrap_or(0)
    }

    fn local_sample_count(&self) -> Option<u64> {
        self.children
            .iter()
            .filter_map(|child| child.replay.local_sample_count())
            .max()
    }

    fn finish(mut self: Box<Self>) -> Result<(), PreparedReplayError> {
        self.flush()?;
        visit_all(self.children, |child| child.replay.finish())
    }
}

/// A configured collector adapted for stable-stack replay.
///
/// Replay-only caches stay outside the ordinary collector type. Capture
/// metadata can be updated, and opcode labels can change between sources
/// after [`Self::reset_stacks`]. Call [`Self::prepare_sample`] for every logical
/// sample before passing accepted samples to [`Self::collect_sample`],
/// preserving their order for each thread.
#[doc(hidden)]
pub struct PreparedReplay(Box<dyn ErasedPreparedReplay>);

impl PreparedReplay {
    fn new<C: ReplayStrategy + 'static>(collector: C) -> Self {
        Self(Box::new(Adapter::new(collector)))
    }

    /// Combine independently prepared collectors into one replay.
    ///
    /// Each collector retains its own filtering and prepared-stack state while
    /// receiving the same input stream.
    ///
    /// # Panics
    ///
    /// Panics when `replays` is empty.
    #[doc(hidden)]
    #[must_use]
    pub fn multiplex(mut replays: Vec<Self>) -> Self {
        assert!(!replays.is_empty(), "prepared replay set cannot be empty");
        if replays.len() == 1 {
            return replays.remove(0);
        }
        Self(Box::new(MultiplexPreparedReplay::new(replays)))
    }

    /// Attach self-describing capture metadata to the wrapped collector.
    pub fn set_capture_metadata(&mut self, metadata: &CaptureMetadata) {
        self.0.set_capture_metadata(metadata);
    }

    /// Update the opcode labels used for stacks prepared or collected later.
    ///
    /// Call [`Self::reset_stacks`] first so pending samples and prepared
    /// stacks keep the previous labels.
    pub fn set_opcode_labels(&mut self, opcode_labels: Option<OpcodeLabels>) {
        self.0.set_opcode_labels(opcode_labels);
    }

    /// Record a live OS thread name in every wrapped collector.
    pub fn set_thread_name(
        &mut self,
        pid: i32,
        tid: u64,
        name: &str,
    ) -> Result<(), PreparedReplayError> {
        self.0.set_thread_name(pid, tid, name)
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
    ///
    /// [`Self::sample_count`] and [`Self::local_sample_count`] do not include a
    /// batch that has not been flushed. A multiplex flush error is terminal.
    /// Some children can accept the batch before a later child fails, so a
    /// retry can duplicate samples in those children. Do not use the replay
    /// again after this error.
    #[inline]
    pub fn flush(&mut self) -> Result<(), PreparedReplayError> {
        self.0.flush()
    }

    /// Flush pending samples and release prepared stacks.
    ///
    /// Previously returned stack ids must not be reused after this call.
    #[doc(hidden)]
    pub fn reset_stacks(&mut self) -> Result<(), PreparedReplayError> {
        self.0.reset_stacks()
    }

    #[must_use]
    #[inline]
    /// Return the wrapped collector's count of flushed logical samples.
    pub fn sample_count(&self) -> u64 {
        self.0.sample_count()
    }

    /// Return the number of samples accepted by the local output collector.
    ///
    /// Returns `None` when this replay has no local output collector.
    #[must_use]
    pub fn local_sample_count(&self) -> Option<u64> {
        self.0.local_sample_count()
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
#[cfg(feature = "pprof")]
impl_from_collector!(PprofCollector);
#[cfg(feature = "pyroscope")]
impl_from_collector!(super::pyroscope::PyroscopeCollector);

#[cfg(test)]
mod tests {
    use super::super::binary_format::Error as BinaryError;
    use super::super::gecko::GeckoReplayError;
    use super::*;
    use chronon_model::FrameInfo;
    use std::cell::Cell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct CountingStats {
        prepared: Rc<Cell<u64>>,
        collected: Rc<Cell<u64>>,
        resets: Rc<Cell<u64>>,
        finished: Rc<Cell<u64>>,
        failure: Rc<Cell<Option<&'static str>>>,
    }

    struct CountingCollector(CountingStats);

    impl Collector for CountingCollector {
        fn collect(
            &mut self,
            _process_id: i32,
            _thread_id: u64,
            _timestamp_us: u64,
            _frame_list: &FrameList,
            _status: ThreadStatus,
        ) -> io::Result<()> {
            unreachable!("prepared replay uses collect_stack")
        }

        fn snapshot(&mut self, _output: &str) -> io::Result<()> {
            Ok(())
        }

        fn finish(self: Box<Self>) -> io::Result<()> {
            self.0.finished.set(self.0.finished.get() + 1);
            self.0
                .failure
                .get()
                .map_or(Ok(()), |message| Err(io::Error::other(message)))
        }

        fn sample_count(&self) -> u64 {
            self.0.collected.get()
        }
    }

    impl ReplayStrategy for CountingCollector {
        type State = ();
        type Stack = ();
        type Batch = Vec<ReplaySampleInfo>;
        type Error = io::Error;

        fn prepare_stack(
            &mut self,
            _state: &mut Self::State,
            _frame_list: &FrameList,
        ) -> io::Result<Option<Self::Stack>> {
            self.0.prepared.set(self.0.prepared.get() + 1);
            Ok(Some(()))
        }

        fn collect_stack(
            &mut self,
            _state: &mut Self::State,
            _process_id: i32,
            _thread_id: u64,
            _stack_id: PreparedStackId,
            _stack: &Self::Stack,
            samples: &Self::Batch,
        ) -> io::Result<()> {
            if let Some(message) = self.0.failure.get() {
                return Err(io::Error::other(message));
            }
            self.0
                .collected
                .set(self.0.collected.get() + samples.len() as u64);
            Ok(())
        }

        fn reset_state(&mut self, _state: &mut Self::State) {
            self.0.resets.set(self.0.resets.get() + 1);
        }
    }

    fn counting_replay() -> (PreparedReplay, CountingStats) {
        let stats = CountingStats {
            prepared: Rc::new(Cell::new(0)),
            collected: Rc::new(Cell::new(0)),
            resets: Rc::new(Cell::new(0)),
            finished: Rc::new(Cell::new(0)),
            failure: Rc::new(Cell::new(None)),
        };
        (PreparedReplay::new(CountingCollector(stats.clone())), stats)
    }

    fn frame_list() -> FrameList {
        let mut frame = FrameInfo::synthetic("work");
        frame.file_name = "worker.py".into();
        frame.location.lineno = 12;
        FrameList::owned(vec![frame])
    }

    #[test]
    fn exhausted_replay_ids_never_wrap_or_reuse_an_identity() {
        let next = AtomicU64::new(u64::MAX - 1);
        assert_eq!(ReplayId::fresh(&next).unwrap().0.get(), u64::MAX - 1);
        for _ in 0..2 {
            assert!(matches!(
                ReplayId::fresh(&next),
                Err(PreparedReplayError::IdentityExhausted)
            ));
            assert_eq!(next.load(Ordering::Relaxed), u64::MAX);
        }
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
        let source = std::error::Error::source(&error).unwrap();
        assert!(source.downcast_ref::<io::Error>().is_some());
    }

    #[test]
    fn io_conversion_reports_the_collectors_own_error() {
        let binary = || BinaryError::IntegerOverflow("frame count");
        let gecko = || GeckoReplayError::ThreadNotPrepared {
            process_id: 1,
            thread_id: 2,
        };
        let cases = [
            (
                PreparedReplayError::strategy(io::Error::other("write failed")),
                io::Error::other("write failed"),
            ),
            (
                PreparedReplayError::strategy(binary()),
                io::Error::from(binary()),
            ),
            (
                PreparedReplayError::strategy(BinaryError::Io(io::Error::other("disk full"))),
                io::Error::other("disk full"),
            ),
            (
                PreparedReplayError::strategy(GeckoReplayError::Io(io::Error::other("spool"))),
                io::Error::other("spool"),
            ),
            (
                PreparedReplayError::strategy(gecko()),
                io::Error::other(gecko()),
            ),
            (
                PreparedReplayError::from(io::Error::other("finish failed")),
                io::Error::other("finish failed"),
            ),
        ];

        for (error, expected) in cases {
            assert_eq!(io::Error::from(error).to_string(), expected.to_string());
        }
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

    #[test]
    fn multiplex_replays_and_resets_every_child() {
        let (first, first_stats) = counting_replay();
        let (second, second_stats) = counting_replay();
        let mut replay = PreparedReplay::multiplex(vec![first, second]);

        for timestamp_us in [10, 20] {
            let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
            let sample = replay
                .prepare_sample(1, 2, timestamp_us, ThreadStatus::ON_CPU)
                .unwrap()
                .unwrap();
            replay.collect_sample(stack, sample).unwrap();
            replay.reset_stacks().unwrap();
            let sample = replay
                .prepare_sample(1, 2, timestamp_us, ThreadStatus::ON_CPU)
                .unwrap()
                .unwrap();
            assert!(matches!(
                replay.collect_sample(stack, sample),
                Err(PreparedReplayError::ForeignStackHandle)
            ));
        }

        for stats in [first_stats, second_stats] {
            assert_eq!(stats.prepared.get(), 2);
            assert_eq!(stats.collected.get(), 2);
            assert_eq!(stats.resets.get(), 2);
        }
    }

    #[test]
    fn failed_reset_preserves_pending_samples_and_handles() {
        let (mut replay, stats) = counting_replay();
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let sample = replay
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        replay.collect_sample(stack, sample).unwrap();
        stats.failure.set(Some("flush failed"));

        assert_eq!(
            replay.reset_stacks().unwrap_err().to_string(),
            "prepared replay strategy failed: flush failed"
        );
        assert_eq!(stats.resets.get(), 0);
        stats.failure.set(None);
        let sample = replay
            .prepare_sample(1, 2, 4, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        replay.collect_sample(stack, sample).unwrap();
        replay.reset_stacks().unwrap();
        assert_eq!(stats.collected.get(), 2);
        assert_eq!(stats.resets.get(), 1);
        let sample = replay
            .prepare_sample(1, 2, 5, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        assert!(matches!(
            replay.collect_sample(stack, sample),
            Err(PreparedReplayError::ForeignStackHandle)
        ));
    }

    #[test]
    fn multiplex_flush_visits_every_child_and_returns_first_error() {
        let (first, first_stats) = counting_replay();
        let (second, second_stats) = counting_replay();
        let (third, third_stats) = counting_replay();
        first_stats.failure.set(Some("first output failed"));
        second_stats.failure.set(Some("second output failed"));
        let mut replay = PreparedReplay::multiplex(vec![first, second, third]);
        let stack = replay.prepare_stack(&frame_list()).unwrap().unwrap();
        let sample = replay
            .prepare_sample(1, 2, 3, ThreadStatus::ON_CPU)
            .unwrap()
            .unwrap();
        replay.collect_sample(stack, sample).unwrap();

        assert_eq!(
            replay.flush().unwrap_err().to_string(),
            "prepared replay strategy failed: first output failed"
        );
        assert_eq!(third_stats.collected.get(), 1);
        assert_eq!(first_stats.finished.get(), 0);
        assert_eq!(second_stats.finished.get(), 0);
    }

    #[test]
    fn multiplex_finish_visits_every_child_and_returns_first_error() {
        let (first, first_stats) = counting_replay();
        let (second, second_stats) = counting_replay();
        let (third, third_stats) = counting_replay();
        first_stats.failure.set(Some("first output failed"));
        second_stats.failure.set(Some("second output failed"));
        let replay = PreparedReplay::multiplex(vec![first, second, third]);

        assert_eq!(
            replay.finish().unwrap_err().to_string(),
            "first output failed"
        );
        for stats in [first_stats, second_stats, third_stats] {
            assert_eq!(stats.finished.get(), 1);
        }
    }
}

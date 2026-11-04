//! Moves native unwind and symbol work off the time-sensitive capture thread.

use std::io;
#[cfg(target_os = "linux")]
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chronon_formats::collectors::CaptureMetadata;
use chronon_unwind::{
    CapturedSampleBatch, DeferredCaptureState, DeferredNativeSetup, NativeProcessorSetup,
    NativeSampleProcessor,
};
use crossbeam_channel::{
    Receiver, RecvTimeoutError, SendTimeoutError, Sender, TryRecvError, TrySendError,
};

use crate::profiler::collector::OwnedRunCollectorRequest;
use crate::profiler::run::sampling::{SampleCollection, SampleLoopResult};
#[cfg(target_os = "linux")]
use crate::profiler::run::DeferredSamples;
use crate::profiler::unwinder::InitializedAnyUnwinder;

const QUEUE_CAPACITY: usize = 4_096;
const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Ordered work sent to the native processor thread.
enum WorkerMessage {
    Iteration {
        timestamp_us: u64,
        interval_ns: Option<f64>,
        batch: CapturedSampleBatch,
        clear_deferred: bool,
        capture_succeeded: bool,
    },
    Barrier(Sender<NativePipelineStats>),
    Snapshot {
        output: String,
        interval_ns: Option<f64>,
        reply: Sender<io::Result<()>>,
    },
    Finish(Option<f64>),
}

#[derive(Default)]
/// Atomic counters shared by the capture and processor threads.
struct PipelineCounters {
    sample_count: AtomicU64,
    processed_iterations: AtomicU64,
    failed_iterations: AtomicU64,
    merge_errors: AtomicU64,
}

#[derive(Clone, Copy, Default)]
/// Counters visible without stopping the native processor thread.
pub struct NativePipelineProgress {
    /// Submitted iterations that are queued or still being processed.
    pub pending_iterations: u64,
    /// Deferred processing failures after successful capture.
    pub failed_iterations: u64,
    /// Current cumulative native/Python merge error count.
    pub merge_errors: u64,
}

/// Final processor counters returned after all submitted work is consumed.
pub struct NativePipelineStats {
    processor: chronon_unwind::NativeProcessorStats,
    processing_time: Duration,
    failed_iterations: u64,
}

impl NativePipelineStats {
    pub fn record_into(self, result: &mut SampleLoopResult, unwinder: &mut InitializedAnyUnwinder) {
        result.successful_attempts = result
            .successful_attempts
            .saturating_sub(self.failed_iterations);
        result.error_count = result.error_count.saturating_add(self.failed_iterations);
        result.total_work_time_secs += self.processing_time.as_secs_f64();
        unwinder.record_deferred_symbolization(self.processor);
    }
}

#[derive(Debug, thiserror::Error)]
/// Startup, channel, or output failure in deferred native processing.
pub enum NativePipelineError {
    #[error("output collector startup failed: {0}")]
    CollectorStartup(#[source] io::Error),
    #[error("native processor startup failed: {0}")]
    Startup(#[source] chronon_unwind::Error),
    #[error("native processor thread startup failed: {0}")]
    ThreadStartup(#[source] io::Error),
    #[error("native processor stopped unexpectedly")]
    Disconnected,
    #[error("native processor thread panicked")]
    Panicked,
    #[error("native processor output failed: {0}")]
    Output(#[from] io::Error),
}

/// Bounded capture-to-processing pipeline for native samples.
///
/// The sampling thread captures registers and stack bytes. The worker owns the
/// native processor and collector. A full queue drops an iteration instead of
/// delaying the next target stop.
pub struct NativePipeline {
    filled: Sender<WorkerMessage>,
    free: Receiver<CapturedSampleBatch>,
    capture: DeferredCaptureState,
    counters: Arc<PipelineCounters>,
    submitted_iterations: u64,
    interval_ns: Option<f64>,
    supports_snapshot: bool,
    cancel: Sender<()>,
    join: Option<JoinHandle<Result<(), NativePipelineError>>>,
    clear_deferred_on_next_iteration: bool,
}

impl NativePipeline {
    pub fn start(
        request: OwnedRunCollectorRequest,
        setup: DeferredNativeSetup,
        capture_metadata: CaptureMetadata,
        weighted_deferred: bool,
    ) -> Result<(Self, Option<String>), NativePipelineError> {
        let (capture, processor_setup) = setup.into_parts();
        let (filled_tx, filled_rx) = crossbeam_channel::bounded(QUEUE_CAPACITY);
        let (free_tx, free_rx) = crossbeam_channel::bounded(1);
        let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
        let counters = Arc::new(PipelineCounters::default());
        let (cancel_tx, cancel_rx) = crossbeam_channel::bounded(1);
        let worker_counters = Arc::clone(&counters);
        let join = std::thread::Builder::new()
            .name("chronon-native-processor".to_string())
            .spawn(move || {
                run_worker(
                    filled_rx,
                    free_tx,
                    request,
                    processor_setup,
                    capture_metadata,
                    weighted_deferred,
                    worker_counters,
                    cancel_rx,
                    ready_tx,
                )
            })
            .map_err(NativePipelineError::ThreadStartup)?;

        // Wait until collector and processor setup completes. If the channel
        // closes, join the worker to keep its concrete startup error.
        let (supports_snapshot, warning) = match ready_rx.recv() {
            Ok(ready) => ready,
            Err(_) => {
                return Err(join_worker(join)
                    .err()
                    .unwrap_or(NativePipelineError::Disconnected));
            }
        };
        Ok((
            Self {
                filled: filled_tx,
                free: free_rx,
                capture,
                counters,
                submitted_iterations: 0,
                interval_ns: None,
                supports_snapshot,
                cancel: cancel_tx,
                join: Some(join),
                clear_deferred_on_next_iteration: false,
            },
            warning,
        ))
    }

    pub fn set_sample_interval_ns(&mut self, interval_ns: f64) {
        self.interval_ns = Some(interval_ns);
    }

    pub fn collect_iteration(
        &mut self,
        unwinder: &mut InitializedAnyUnwinder,
        timestamp_us: u64,
    ) -> SampleCollection {
        if self.filled.is_full() {
            // Do not capture work that cannot be queued. Linux may have an
            // asynchronous stop in flight, so release it before reporting the
            // dropped iteration.
            #[cfg(target_os = "linux")]
            let release_result = unwinder.release_outstanding_stops();
            #[cfg(target_os = "macos")]
            let release_result = Ok(());
            self.clear_deferred_on_next_iteration = true;
            return SampleCollection::Dropped(release_result);
        }
        let batch = match self.free.try_recv() {
            Ok(batch) => batch,
            Err(TryRecvError::Empty) => CapturedSampleBatch::default(),
            Err(TryRecvError::Disconnected) => return processor_gone(unwinder, 0),
        };
        let (batch, thread_count, capture_result) =
            unwinder.capture_deferred_batch(&mut self.capture, batch);
        let clear_deferred = std::mem::take(&mut self.clear_deferred_on_next_iteration);
        let iteration = WorkerMessage::Iteration {
            timestamp_us,
            interval_ns: self.interval_ns,
            batch,
            clear_deferred,
            capture_succeeded: capture_result.is_ok(),
        };
        if self.filled.try_send(iteration).is_err() {
            return processor_gone(unwinder, thread_count);
        }
        self.submitted_iterations = self.submitted_iterations.saturating_add(1);
        SampleCollection::Captured(capture_result, thread_count)
    }

    pub fn sample_count(&self) -> u64 {
        self.counters.sample_count.load(Ordering::Relaxed)
    }

    pub fn progress(&self) -> NativePipelineProgress {
        let processed_iterations = self.counters.processed_iterations.load(Ordering::Relaxed);
        NativePipelineProgress {
            pending_iterations: self
                .submitted_iterations
                .saturating_sub(processed_iterations),
            failed_iterations: self.counters.failed_iterations.load(Ordering::Relaxed),
            merge_errors: self.counters.merge_errors.load(Ordering::Relaxed),
        }
    }

    pub fn supports_snapshot(&self) -> bool {
        self.supports_snapshot
    }

    pub fn take_error(&mut self) -> Option<NativePipelineError> {
        if !self.worker_has_stopped() {
            return None;
        }
        Some(self.worker_stopped_error())
    }

    pub fn snapshot(&mut self, output: &str) -> io::Result<()> {
        let interval_ns = self.interval_ns;
        self.request(|reply| WorkerMessage::Snapshot {
            output: output.to_string(),
            interval_ns,
            reply,
        })
        .map_err(pipeline_error_to_io)?
    }

    #[cfg(target_os = "linux")]
    pub fn clear_deferred(&mut self) {
        self.clear_deferred_on_next_iteration = true;
    }

    /// Wait for every earlier iteration and return a consistent stats snapshot.
    pub fn drain(
        &mut self,
        mut on_wait: impl FnMut(),
    ) -> Result<NativePipelineStats, NativePipelineError> {
        let (reply, response) = crossbeam_channel::bounded(1);
        // The channel is FIFO. A barrier reply means every message submitted
        // before it has finished processing.
        send_while_waiting(&self.filled, WorkerMessage::Barrier(reply), &mut on_wait)
            .map_err(|_| self.worker_stopped_error())?;
        recv_while_waiting(&response, on_wait).ok_or_else(|| self.worker_stopped_error())
    }

    pub fn finish(mut self) -> Result<(), NativePipelineError> {
        self.filled
            .send(WorkerMessage::Finish(self.interval_ns))
            .map_err(|_| self.worker_stopped_error())?;
        self.join
            .take()
            .map_or(Err(NativePipelineError::Disconnected), join_worker)
    }

    fn worker_stopped_error(&mut self) -> NativePipelineError {
        if let Some(join) = self.join.take() {
            return join_worker(join)
                .err()
                .unwrap_or(NativePipelineError::Disconnected);
        }
        NativePipelineError::Disconnected
    }

    fn worker_has_stopped(&self) -> bool {
        self.join.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn request<T>(
        &mut self,
        message: impl FnOnce(Sender<T>) -> WorkerMessage,
    ) -> Result<T, NativePipelineError> {
        let (reply, response) = crossbeam_channel::bounded(1);
        self.filled
            .send(message(reply))
            .map_err(|_| self.worker_stopped_error())?;
        response.recv().map_err(|_| self.worker_stopped_error())
    }
}

fn send_while_waiting<T>(
    sender: &Sender<T>,
    mut value: T,
    mut on_wait: impl FnMut(),
) -> Result<(), T> {
    loop {
        match sender.send_timeout(value, DRAIN_POLL_INTERVAL) {
            Ok(()) => return Ok(()),
            Err(SendTimeoutError::Timeout(returned)) => {
                value = returned;
                on_wait();
            }
            Err(SendTimeoutError::Disconnected(returned)) => return Err(returned),
        }
    }
}

fn recv_while_waiting<T>(response: &Receiver<T>, mut on_wait: impl FnMut()) -> Option<T> {
    loop {
        match response.recv_timeout(DRAIN_POLL_INTERVAL) {
            Ok(value) => return Some(value),
            Err(RecvTimeoutError::Timeout) => on_wait(),
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn processor_gone(_unwinder: &mut InitializedAnyUnwinder, thread_count: u32) -> SampleCollection {
    #[cfg(target_os = "linux")]
    if let Err(error) = _unwinder.drain_and_release_outstanding_stops() {
        return SampleCollection::Captured(Err(error), thread_count);
    }
    SampleCollection::Captured(
        Err(chronon::Error::InvalidData(
            "native processor stopped unexpectedly".to_string(),
        )),
        thread_count,
    )
}

fn pipeline_error_to_io(error: NativePipelineError) -> io::Error {
    match error {
        NativePipelineError::Output(error) => error,
        error => io::Error::other(error),
    }
}

fn join_worker(
    join: JoinHandle<Result<(), NativePipelineError>>,
) -> Result<(), NativePipelineError> {
    join.join().unwrap_or(Err(NativePipelineError::Panicked))
}

impl Drop for NativePipeline {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            // Drop is the abort path. Cancellation has priority in the worker,
            // so queued samples need not be written before the join returns.
            let _ = self.cancel.try_send(());
            let _ = join.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Own the deferred collector and process capture batches until finish or cancel.
fn run_worker(
    filled: Receiver<WorkerMessage>,
    free: Sender<CapturedSampleBatch>,
    request: OwnedRunCollectorRequest,
    setup: NativeProcessorSetup,
    capture_metadata: CaptureMetadata,
    weighted_deferred: bool,
    counters: Arc<PipelineCounters>,
    cancel: Receiver<()>,
    ready: Sender<(bool, Option<String>)>,
) -> Result<(), NativePipelineError> {
    #[cfg(target_os = "linux")]
    let interval_us = request.sample_interval_us;
    #[cfg(target_os = "macos")]
    let _ = weighted_deferred;
    let process_id = request.pid;
    let mut processor = NativeSampleProcessor::new(setup).map_err(NativePipelineError::Startup)?;
    let (mut collector, warning) = request
        .build()
        .map_err(NativePipelineError::CollectorStartup)?;
    collector.set_capture_metadata(&capture_metadata);
    let supports_snapshot = collector.supports_snapshot();
    let mut processing_time = Duration::ZERO;
    #[cfg(target_os = "linux")]
    let mut deferred = DeferredSamples::new(
        process_id,
        interval_us.map(NonZeroU64::get),
        weighted_deferred,
    );
    if ready.send((supports_snapshot, warning)).is_err() {
        return Ok(());
    }

    loop {
        // Cancellation wins over queued work. Normal completion uses the
        // ordered Finish message and therefore finalizes the collector.
        let message = crossbeam_channel::select_biased! {
            recv(cancel) -> _ => return Ok(()),
            recv(filled) -> message => match message {
                Ok(message) => message,
                Err(_) => return Ok(()),
            },
        };
        let interval_ns = match &message {
            WorkerMessage::Iteration { interval_ns, .. }
            | WorkerMessage::Snapshot { interval_ns, .. }
            | WorkerMessage::Finish(interval_ns) => *interval_ns,
            WorkerMessage::Barrier(_) => None,
        };
        if let Some(interval_ns) = interval_ns {
            collector.set_sample_interval_ns(interval_ns);
        }
        match message {
            WorkerMessage::Iteration {
                timestamp_us,
                batch,
                clear_deferred,
                capture_succeeded,
                ..
            } => {
                let processing_started = Instant::now();
                #[cfg(target_os = "linux")]
                if clear_deferred {
                    deferred.clear();
                }
                #[cfg(target_os = "macos")]
                let _ = clear_deferred;
                let processed = processor.process_batch(batch, |sample| {
                    #[cfg(target_os = "linux")]
                    {
                        deferred.collect(collector.as_mut(), timestamp_us, sample)
                    }
                    #[cfg(target_os = "macos")]
                    {
                        if sample.frames.is_empty() {
                            return Ok(());
                        }
                        collector.collect(
                            process_id,
                            sample.thread_id.as_u64(),
                            timestamp_us,
                            sample.frames,
                            sample.status,
                        )
                    }
                })?;
                let (batch, failed) = processed.into_parts();
                processing_time += processing_started.elapsed();
                counters
                    .processed_iterations
                    .fetch_add(1, Ordering::Relaxed);
                // Count processing failures only when capture itself worked.
                // The sampling loop already accounts for capture failures.
                if failed && capture_succeeded {
                    counters.failed_iterations.fetch_add(1, Ordering::Relaxed);
                }
                let stats = processor.stats();
                counters
                    .merge_errors
                    .store(stats.merge_error_count(), Ordering::Relaxed);
                counters
                    .sample_count
                    .store(collector.sample_count(), Ordering::Relaxed);
                match free.try_send(batch) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => return Ok(()),
                }
            }
            WorkerMessage::Barrier(reply) => {
                let _ = reply.send(NativePipelineStats {
                    processor: processor.stats(),
                    processing_time,
                    failed_iterations: counters.failed_iterations.load(Ordering::Relaxed),
                });
            }
            WorkerMessage::Snapshot { output, reply, .. } => {
                let result = collector.snapshot(&output);
                let _ = reply.send(result);
            }
            WorkerMessage::Finish(_) => {
                return collector.finish().map_err(NativePipelineError::Output);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_wait_callback_runs_while_sending_and_receiving() {
        let (filled, queued) = crossbeam_channel::bounded(1);
        filled.send(1).unwrap();
        let (sender, receiver) = crossbeam_channel::bounded(1);
        let mut waits = 0;
        send_while_waiting(&filled, 2, || {
            waits += 1;
            queued.try_recv().unwrap();
        })
        .unwrap();
        let value = recv_while_waiting(&receiver, || {
            waits += 1;
            sender.try_send(7).unwrap();
        });

        assert_eq!(value, Some(7));
        assert_eq!(waits, 2);
    }
}

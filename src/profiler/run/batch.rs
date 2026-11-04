//! Whole-process capture for the shared sampling loop.
//!
//! Each attempt reads every thread at once, empty stacks included, in
//! interpreter/thread order, and is stamped after the capture completes.

use super::sample_loop::CaptureSink;
use super::sampling::{SampleCollection, SampleTiming, SamplingError};
use crate::profiler::unwinder::InitializedAnyUnwinder;
use crate::InterpreterResult;

/// Receives each successful whole-process capture.
pub trait BatchHandler {
    type Error: From<SamplingError>;

    /// Store a capture taken at `timestamp_us`. Return `false` to end sampling.
    fn handle(
        &mut self,
        timestamp_us: u64,
        interpreters: &[InterpreterResult],
    ) -> Result<bool, Self::Error>;

    fn set_sample_interval_ns(&mut self, _interval_ns: f64) -> Result<(), Self::Error> {
        Ok(())
    }

    fn before_sample(&mut self) -> Result<bool, Self::Error> {
        Ok(true)
    }

    fn sample_count(&self) -> u64 {
        0
    }
}

/// [`CaptureSink`] that hands whole-process captures to a [`BatchHandler`].
pub struct BatchSink<H>(pub H);

impl<H: BatchHandler> CaptureSink for BatchSink<H> {
    type Error = H::Error;

    fn set_sample_interval_ns(&mut self, interval_ns: f64) -> Result<(), Self::Error> {
        self.0.set_sample_interval_ns(interval_ns)
    }

    fn collect_iteration(
        &mut self,
        unwinder: &mut InitializedAnyUnwinder,
        timing: &SampleTiming,
    ) -> Result<SampleCollection, H::Error> {
        let interpreters = match unwinder.get_stack_trace() {
            Ok(interpreters) => interpreters,
            Err(error) => return Ok(SampleCollection::Captured(Err(error), 0)),
        };
        let thread_count = interpreters
            .iter()
            .map(|interpreter| interpreter.threads.len())
            .sum::<usize>();
        if !self
            .0
            .handle(timing.clock.saturating_timestamp(), &interpreters)?
        {
            return Ok(SampleCollection::Finished);
        }
        Ok(SampleCollection::Captured(
            Ok(()),
            u32::try_from(thread_count).unwrap_or(u32::MAX),
        ))
    }

    fn before_sample(&mut self) -> Result<bool, Self::Error> {
        self.0.before_sample()
    }
    fn sample_count(&self) -> u64 {
        self.0.sample_count()
    }
}

use std::time::{Duration, Instant};

use super::unwinder::{AnyUnwinder, InitUnwinder, InitializedAnyUnwinder};

const PROGRESS_INTERVAL: u64 = 10_000;

pub(crate) struct BenchmarkRequest {
    pub(crate) pid: i32,
    pub(crate) duration: Duration,
    pub(crate) thread_selection: chronon::ThreadSelection,
    pub(crate) unwinder: chronon::UnwinderConfig,
}

#[derive(Clone, Copy)]
pub(crate) struct BenchmarkProgress {
    pub(crate) total_attempts: u64,
    pub(crate) success_rate: f64,
    pub(crate) work_rate: f64,
    pub(crate) average_work_time_us: f64,
}

#[derive(Clone, Copy)]
pub(crate) enum BenchmarkEvent {
    InitializingNative,
    Initialized,
    SamplingStarted,
    Progress(BenchmarkProgress),
    Finished,
}

pub(crate) struct BenchmarkResults {
    pub(crate) wall_time: f64,
    pub(crate) total_attempts: u64,
    pub(crate) sample_count: u64,
    pub(crate) fail_count: u64,
    pub(crate) total_work_time: f64,
}

pub(crate) struct BenchmarkRun {
    pub(crate) unwinder: InitializedAnyUnwinder,
    pub(crate) results: BenchmarkResults,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BenchmarkError<E> {
    #[error("could not attach benchmark unwinder")]
    Attach(#[source] chronon::Error),
    #[error("could not initialize benchmark unwinder")]
    Initialize(#[source] chronon::Error),
    #[error("benchmark event handling failed")]
    Event(#[source] E),
}

pub(crate) fn execute<E>(
    request: BenchmarkRequest,
    mut event: impl FnMut(BenchmarkEvent) -> Result<(), E>,
) -> Result<BenchmarkRun, BenchmarkError<E>> {
    let unwinder =
        AnyUnwinder::create(request.pid, request.unwinder).map_err(BenchmarkError::Attach)?;
    if unwinder.has_native() {
        event(BenchmarkEvent::InitializingNative).map_err(BenchmarkError::Event)?;
    }
    let mut unwinder = unwinder
        .init(request.thread_selection)
        .map_err(BenchmarkError::Initialize)?;
    event(BenchmarkEvent::Initialized).map_err(BenchmarkError::Event)?;
    let results = sample(&mut unwinder, request.duration, &mut event)?;
    Ok(BenchmarkRun { unwinder, results })
}

fn sample<E>(
    unwinder: &mut InitializedAnyUnwinder,
    duration: Duration,
    event: &mut impl FnMut(BenchmarkEvent) -> Result<(), E>,
) -> Result<BenchmarkResults, BenchmarkError<E>> {
    let mut sample_count = 0;
    let mut fail_count = 0;
    let mut total_work_time = 0.0;
    let mut total_attempts = 0;
    let start_time = Instant::now();
    event(BenchmarkEvent::SamplingStarted).map_err(BenchmarkError::Event)?;

    while start_time.elapsed() < duration {
        total_attempts += 1;
        let work_start = Instant::now();
        match unwinder.get_stack_trace() {
            Ok(result) if !result.is_empty() => sample_count += 1,
            Ok(_) => {}
            Err(_) => fail_count += 1,
        }
        total_work_time += work_start.elapsed().as_secs_f64();

        if total_attempts % PROGRESS_INTERVAL == 0 {
            let work_rate = if total_work_time > 0.0 {
                total_attempts as f64 / total_work_time
            } else {
                0.0
            };
            event(BenchmarkEvent::Progress(BenchmarkProgress {
                total_attempts,
                success_rate: sample_count as f64 / total_attempts as f64 * 100.0,
                work_rate,
                average_work_time_us: total_work_time / total_attempts as f64 * 1e6,
            }))
            .map_err(BenchmarkError::Event)?;
        }
    }

    event(BenchmarkEvent::Finished).map_err(BenchmarkError::Event)?;
    Ok(BenchmarkResults {
        wall_time: start_time.elapsed().as_secs_f64(),
        total_attempts,
        sample_count,
        fail_count,
        total_work_time,
    })
}

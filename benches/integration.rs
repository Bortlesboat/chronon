//! Benchmarks for stack capture, collectors, replay, locals, and dump output.

use chronon::{
    FrameRef, HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder,
    InterpreterResult, NativeUnwindConfig, ProfilingConfig, PythonUnwindConfig, PythonUnwinder,
    ThreadSelection, UnwinderConfig,
};
use divan::Bencher;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

// Match the allocator used by the CLI, including locals and collector buffers.
#[cfg(not(feature = "bench-alloc"))]
#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "bench-alloc")]
#[global_allocator]
static GLOBAL_ALLOC: divan::AllocProfiler<mimalloc::MiMalloc> =
    divan::AllocProfiler::new(mimalloc::MiMalloc);

const READY_TIMEOUT: Duration = Duration::from_secs(30);
const WARMUP_SAMPLES: usize = 200;

/// Samples inspected when checking a fixture's shape.
const SHAPE_CHECK_SAMPLES: usize = 100;

/// Sampling a live process races the interpreter. Reject a row when failed
/// completed captures exceed this fraction; pending stops are reported separately.
const MAX_SAMPLE_FAILURE_RATE: f64 = 0.02;

// Each fixture prints READY once and then never writes again, so the harness can
// wait on a signal instead of sleeping. Later output would fill the pipe and
// block the target mid-benchmark.

/// Shallow running stack, where per-sample fixed cost dominates.
const SHALLOW_SOURCE: &str = r#"
import math

def compute():
    total = 0.0
    for i in range(1000):
        total += math.sqrt(float(i + 1))
    return total

def level3(): return compute()
def level2(): return level3()
def level1(): return level2()

print("READY", flush=True)
while True:
    level1()
"#;

/// A changing thirty-function call chain with a distinct code object at each
/// level, so the frame cache only partly applies.
const NESTED_SOURCE: &str = r#"
import math

def leaf():
    total = 0.0
    for i in range(200):
        total += math.sqrt(float(i + 1))
    return total

DEPTH = 30
src = [f"def f{n}():\n    return f{n + 1}()\n" for n in range(DEPTH - 1)]
src.append(f"def f{DEPTH - 1}():\n    return leaf()\n")
exec("\n".join(src))

print("READY", flush=True)
while True:
    f0()
"#;

// Park in a system library so runtime filtering leaves native frames on both
// platforms. Crypto can be linked into Python's image and filtered out entirely.
const NATIVE_NESTED_SOURCE: &str = r#"
import time

def leaf():
    time.sleep(10000)

src = [f"def f{n}():\n    return f{n + 1}()\n" for n in range(29)]
src.append("def f29():\n    return leaf()\n")
exec("\n".join(src))
print("READY", flush=True)
while True:
    f0()
"#;

/// Deep stack parked in a syscall, so it never changes. A boundary case that
/// isolates per-frame cost, and on interpreters exporting `last_profiled_frame`
/// shows the frame cache serving a whole stack from one anchor.
const DEEP_STATIC_SOURCE: &str = r"
import time

def recurse(n):
    if n <= 1:
        print('READY', flush=True)
        time.sleep(10000)
        return 1
    return n * recurse(n - 1)

recurse(900)
";

/// Nine threads synchronized before READY so each capture sees a fixed count.
const THREADS_SOURCE: &str = r"
import threading, math

NUM_WORKERS = 8

def cpu_work():
    total = 0.0
    for i in range(2000):
        total += math.sqrt(float(i + 1)) * math.sin(float(i))
    return total

barrier = threading.Barrier(NUM_WORKERS + 1)

def worker():
    barrier.wait()
    while True:
        cpu_work()

for _ in range(NUM_WORKERS):
    threading.Thread(target=worker, daemon=True).start()

barrier.wait()
print('READY', flush=True)
while True:
    cpu_work()
";

/// A fixture script together with the shape it is expected to produce, so the
/// two cannot drift apart when a script is edited.
struct Workload {
    source: &'static str,
    shape: Shape,
}

const SHALLOW: Workload = Workload {
    source: SHALLOW_SOURCE,
    shape: Shape::new(1, 4),
};

/// DEPTH is 30 in the script; the bound allows for the walk starting mid-chain.
const NESTED: Workload = Workload {
    source: NESTED_SOURCE,
    shape: Shape::new(1, 25),
};

const NATIVE_NESTED: Workload = Workload {
    source: NATIVE_NESTED_SOURCE,
    shape: Shape::new(1, 25),
};

/// recurse(900) in the script.
const DEEP_STATIC: Workload = Workload {
    source: DEEP_STATIC_SOURCE,
    shape: Shape::new(1, 800),
};

/// NUM_WORKERS is 8 in the script, plus the main thread.
const THREADS: Workload = Workload {
    source: THREADS_SOURCE,
    shape: Shape::new(9, 18),
};

/// Counts describing a sample, used both as what a fixture is expected to
/// produce and as what it actually produced. The expected values are lower
/// bounds, loose on purpose: they catch an empty, truncated, or error-path
/// sample rather than pinning an exact stack.
#[derive(Clone, Copy, Debug, Default)]
struct Shape {
    threads: usize,
    frames: usize,
    native_frames: usize,
}

impl Shape {
    const fn new(threads: usize, frames: usize) -> Self {
        Self {
            threads,
            frames,
            native_frames: 0,
        }
    }

    /// Counts Python and native frames separately. `FrameList::len()` reports
    /// both on a hybrid stack, so counting with it would let a stack of purely
    /// native frames satisfy a Python frame bound, which is the shape a failed
    /// Python/native merge produces.
    /// Native unwinding is expected to contribute at least one frame.
    const fn with_native(self) -> Self {
        Self {
            native_frames: 1,
            ..self
        }
    }

    fn of(results: &[InterpreterResult]) -> Self {
        let mut shape = Self::new(0, 0);
        for thread in results.iter().flat_map(|result| &result.threads) {
            shape.threads += 1;
            for frame in thread.stack.iter_all() {
                match frame {
                    FrameRef::Python(_) => shape.frames += 1,
                    FrameRef::Native(_) => shape.native_frames += 1,
                }
            }
        }
        shape
    }

    fn max(self, other: Self) -> Self {
        Self {
            threads: self.threads.max(other.threads),
            frames: self.frames.max(other.frames),
            native_frames: self.native_frames.max(other.native_frames),
        }
    }

    fn satisfied_by(self, seen: Self) -> bool {
        seen.threads >= self.threads
            && seen.frames >= self.frames
            && seen.native_frames >= self.native_frames
    }

    fn check(self, label: &str, seen: Self) {
        assert!(
            seen.threads >= self.threads,
            "{label}: sampled {} threads, expected at least {}",
            seen.threads,
            self.threads
        );
        assert!(
            seen.frames >= self.frames,
            "{label}: sampled {} Python frames across {} threads, expected at least {}. \
             A short stack here means the walk is failing and the benchmark would be \
             timing the error path.",
            seen.frames,
            seen.threads,
            self.frames
        );
        assert!(
            seen.native_frames >= self.native_frames,
            "{label}: sampled {} native frames, expected at least {}. \
             Native unwinding is not working against this interpreter build.",
            seen.native_frames,
            self.native_frames
        );
    }
}

/// Stop-aware validation shared by streaming capture benchmarks.
#[derive(Debug, Default)]
struct CapturePass {
    shape: Shape,
    pending: usize,
    incomplete: bool,
    missing_python: bool,
    error: Option<chronon::Error>,
}

impl CapturePass {
    /// Pending stops have no captured stack and must not reach a collector.
    fn observe(&mut self, sample: &chronon::ThreadSample<'_>) -> bool {
        self.incomplete |= sample.incomplete_reason.is_some();
        if matches!(
            sample.stop_state,
            chronon_unwind::ThreadStopState::Pending(_)
        ) {
            self.pending += 1;
            self.incomplete |= !sample.frames.is_empty();
            return false;
        }
        self.shape.threads += 1;
        let before = self.shape.frames;
        for frame in sample.frames.iter_all() {
            match frame {
                FrameRef::Python(_) => self.shape.frames += 1,
                FrameRef::Native(_) => self.shape.native_frames += 1,
            }
        }
        self.missing_python |= sample.interpreter_id.is_some() && self.shape.frames == before;
        true
    }

    fn require_threads(&mut self, minimum: usize) {
        self.incomplete |= self.shape.threads + self.pending < minimum;
    }

    fn is_useful(&self, native: bool) -> bool {
        self.error.is_none()
            && !self.incomplete
            && self.pending == 0
            && !self.missing_python
            && self.shape.frames > 0
            && (!native || self.shape.native_frames > 0)
    }
}

fn capture_pass(unwinder: &mut impl chronon::capture::unwinder::InitUnwinder) -> CapturePass {
    let mut pass = CapturePass::default();
    pass.error = unwinder
        .for_each_thread_sample(|sample| {
            pass.observe(&sample);
            Ok(())
        })
        .err();
    pass
}

/// Count one completed capture attempt, with pending-only waits inside its timer.
fn complete_attempt(
    label: &str,
    health: &mut Health,
    native: bool,
    mut sample: impl FnMut() -> CapturePass,
) -> CapturePass {
    let mut deadline = None;
    loop {
        let pass = sample();
        health.pending += u64::from(pass.pending > 0);
        if pass.error.is_some() || pass.incomplete || pass.shape.threads > 0 || pass.pending == 0 {
            health.record(pass.is_useful(native));
            return pass;
        }
        // Clock reads and yields are confined to the pending path.
        let deadline =
            deadline.get_or_insert_with(|| std::time::Instant::now() + Duration::from_secs(1));
        assert!(
            std::time::Instant::now() < *deadline,
            "{label}: capture remained pending for one second; {} pending polls",
            health.pending
        );
        std::thread::yield_now();
    }
}

/// Sample outcomes during a timed run, checked once `bench_local` returns.
#[derive(Clone, Copy, Default)]
struct Health {
    ok: u64,
    failed: u64,
    pending: u64,
}

struct HealthReport {
    label: String,
    health: Health,
}

static HEALTH_REPORTS: std::sync::Mutex<Vec<HealthReport>> = std::sync::Mutex::new(Vec::new());

impl Health {
    /// `measured` is whether the sample actually produced threads, not merely
    /// whether the call returned `Ok`. Both sampling entry points can succeed
    /// while collecting nothing, and a benchmark of that is a benchmark of
    /// nothing.
    fn record(&mut self, measured: bool) {
        if measured {
            self.ok += 1;
        } else {
            self.failed += 1;
        }
    }

    fn assert_healthy(&self, label: &str) {
        self.assert_healthy_with_details(label, "");
    }

    fn assert_healthy_with_details(&self, label: &str, details: impl std::fmt::Display) {
        let total = self.ok + self.failed;
        assert!(
            total > 0,
            "{label}: no completed samples ({} pending polls). {details}",
            self.pending
        );
        #[allow(clippy::cast_precision_loss)]
        let rate = self.failed as f64 / total as f64;
        assert!(
            rate <= MAX_SAMPLE_FAILURE_RATE,
            "{label}: {} of {total} completed samples failed ({:.1}%), {} pending polls. \
             Capture rejection rate exceeded the {:.0}% limit; benchmark results are unreliable. {details}",
            self.failed,
            rate * 100.0,
            self.pending,
            MAX_SAMPLE_FAILURE_RATE * 100.0
        );
        HEALTH_REPORTS
            .lock()
            .expect("benchmark health reports")
            .push(HealthReport {
                label: label.to_owned(),
                health: *self,
            });
    }
}

/// A running workload process, killed when dropped.
struct Target {
    child: Child,
    pid: i32,
}

impl Target {
    fn spawn(script: &str) -> Self {
        let python = python_path();
        let child = Command::new(&python)
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {python}: {e}"));

        let pid = i32::try_from(child.id()).expect("child PID fits i32");
        // Own the child before any fallible readiness checks.
        let mut target = Self { child, pid };
        let stdout = target.child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(stdout).read_line(&mut line).is_ok();
            let _ = tx.send(read && line.trim() == "READY");
        });

        match rx.recv_timeout(READY_TIMEOUT) {
            Ok(true) => {}
            Ok(false) => panic!("fixture exited before reporting READY"),
            Err(_) => panic!("fixture did not report READY within {READY_TIMEOUT:?}"),
        }

        target
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        // SAFETY: self.pid belongs to the child owned by this target.
        unsafe {
            libc::kill(self.pid, libc::SIGTERM);
        }
        for _ in 0..20 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }

        let _ = self.child.kill();
        for _ in 0..50 {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Ok(Some(_)) | Err(_) => return,
            }
        }

        // SAFETY: self.pid still names the owned child if graceful shutdown timed out.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
    }
}

type PythonFixture = Fixture<InitializedPythonUnwinder>;
type HybridFixture = Fixture<InitializedHybridUnwinder>;

/// A live target plus an unwinder attached to it, with its shape checked.
struct Fixture<U> {
    unwinder: U,
    _target: Target,
    health: Health,
}

/// Shared so the Python and hybrid fixtures differ only in native unwinding.
/// Frame caching in particular has to match, or a native benchmark compared
/// against its Python counterpart measures cache misses as well as native cost.
fn unwinder_config(blocking: bool, native: bool) -> UnwinderConfig {
    UnwinderConfig {
        python: PythonUnwindConfig {
            gc: true,
            frame_cache: Some(chronon::FrameCacheConfig::default()),
            track_imports: true,
            ..Default::default()
        },
        profiling: ProfilingConfig {
            blocking,
            ..Default::default()
        },
        native: NativeUnwindConfig {
            enabled: native,
            engine: chronon::NativeConfig {
                hide_python_runtime: true,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

impl Fixture<InitializedPythonUnwinder> {
    fn spawn(label: &str, workload: &Workload, blocking: bool) -> Self {
        Self::with_config(
            label,
            workload,
            unwinder_config(blocking, false),
            ThreadSelection::AllThreads,
        )
    }

    fn with_config(
        label: &str,
        workload: &Workload,
        config: UnwinderConfig,
        threads: ThreadSelection,
    ) -> Self {
        let target = Target::spawn(workload.source);
        let mut unwinder = PythonUnwinder::with_config(target.pid, config)
            .unwrap_or_else(|e| panic!("{label}: failed to attach: {e}"))
            .init(threads)
            .unwrap_or_else(|e| panic!("{label}: failed to initialise: {e}"));

        warm_and_check(label, workload.shape, || unwinder.get_stack_trace());
        Self::new(target, unwinder)
    }
}

impl Fixture<InitializedHybridUnwinder> {
    fn with_symbols(
        label: &str,
        workload: &Workload,
        symbols: chronon::NativeSymbolizationMode,
    ) -> Self {
        let target = Target::spawn(workload.source);
        let mut config = unwinder_config(false, true);
        config.native.engine.symbolization_mode = symbols;
        let mut unwinder = HybridUnwinder::attach_with_config(target.pid, config)
            .unwrap_or_else(|e| panic!("{label}: failed to attach: {e}"))
            .init(ThreadSelection::AllThreads)
            .unwrap_or_else(|e| panic!("{label}: failed to initialise: {e}"));

        warm_and_check(label, workload.shape.with_native(), || {
            unwinder.get_stack_trace()
        });
        Self::new(target, unwinder)
    }
}

impl<U> Fixture<U> {
    fn new(target: Target, unwinder: U) -> Self {
        Self {
            _target: target,
            unwinder,
            health: Health::default(),
        }
    }
}

fn python(label: &str, workload: &Workload) -> PythonFixture {
    PythonFixture::spawn(label, workload, false)
}

fn blocking(label: &str, workload: &Workload) -> PythonFixture {
    PythonFixture::spawn(label, workload, true)
}

fn hybrid(label: &str, workload: &Workload) -> HybridFixture {
    HybridFixture::with_symbols(label, workload, chronon::NativeSymbolizationMode::Full)
}

/// Runs `sample` under the timer and checks the failure rate afterwards.
///
/// `sample` reports whether the call actually produced threads, since both
/// sampling entry points can return `Ok` having collected nothing.
fn drive<U>(
    bencher: Bencher,
    label: &str,
    fixture: &mut Fixture<U>,
    mut sample: impl FnMut(&mut U) -> bool,
) {
    let Fixture {
        unwinder, health, ..
    } = fixture;
    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| health.record(sample(unwinder)));
    health.assert_healthy(label);
}

/// Warms caches, then checks the largest sample seen against the expected shape.
///
/// Fixtures whose stack keeps rebuilding are briefly shallow between iterations,
/// so one sample cannot tell a broken walk from a target caught between calls.
fn warm_and_check<F>(label: &str, shape: Shape, mut sample: F)
where
    F: FnMut() -> chronon::Result<Vec<InterpreterResult>>,
{
    for _ in 0..WARMUP_SAMPLES {
        let _ = sample();
    }

    let mut seen = Shape::new(0, 0);
    let mut last_error = None;
    for _ in 0..SHAPE_CHECK_SAMPLES {
        match sample() {
            Ok(results) => seen = seen.max(Shape::of(&results)),
            Err(error) => last_error = Some(error.to_string()),
        }
        if !shape.satisfied_by(seen) {
            // READY can precede entry into the steady workload. Give the target
            // a turn even when it shares the profiler's CPU.
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    assert!(
        seen.threads > 0,
        "{label}: every sample failed after warmup ({last_error:?}). \
         This interpreter cannot be sampled by this build of chronon."
    );
    shape.check(label, seen);
}

mod unwind;

mod locals;
mod pipeline;
mod replay;

fn main() {
    divan::Divan::default()
        .sample_count(100)
        .skip_ext_time(true)
        .config_with_args()
        .main();
    print_health();
}

fn print_health() {
    let reports = HEALTH_REPORTS.lock().expect("benchmark health reports");
    if reports.is_empty() {
        return;
    }
    let mut total = Health::default();
    for report in reports.iter() {
        total.ok += report.health.ok;
        total.failed += report.health.failed;
        total.pending += report.health.pending;
    }
    println!(
        "\nLive sample checks: {} useful, {} pending polls, {} rejected",
        total.ok, total.pending, total.failed
    );
    for report in reports
        .iter()
        .filter(|r| r.health.pending > 0 || r.health.failed > 0)
    {
        println!(
            "  {}: {} useful, {} pending, {} rejected",
            report.label, report.health.ok, report.health.pending, report.health.failed
        );
    }
}

fn python_path() -> String {
    std::env::var("CHRONON_BENCH_PYTHON").expect(
        "Python fixtures require CHRONON_BENCH_PYTHON=/path/to/python; \
         use a supported CPython build",
    )
}

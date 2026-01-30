//! Integration benchmarks for chronon-rs
//!
//! These benchmarks spawn Python subprocess fixtures and measure the performance
//! of stack trace collection under various scenarios.
//!
//! Run with:
//!   `CHRONON_BENCH_PYTHON=/path/to/python3.15` cargo bench
//!
//! The `CHRONON_BENCH_PYTHON` environment variable is required and must point
//! to a Python 3.15+ interpreter with remote debugging support.

use chronon::{
    HybridUnwinder, InitializedHybridUnwinder, InitializedPythonUnwinder, NativeUnwindConfig,
    ProfilingConfig, PythonUnwinder, UnwinderConfig,
};
use divan::{black_box, Bencher};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Get the Python interpreter path from environment variable (required)
fn python_path() -> String {
    std::env::var("CHRONON_BENCH_PYTHON").unwrap_or_else(|_| {
        // This shouldn't be reached if main() check works, but just in case
        eprintln!("\x1b[31mError: CHRONON_BENCH_PYTHON not set\x1b[0m");
        std::process::exit(1);
    })
}

// These are based on CPython's Tools/inspection/benchmark_external_inspection.py

/// Simple deterministic workload - consistent loop for stable benchmarking
/// Uses a tight computation loop that maintains consistent stack depth
const SCRIPT_BASIC: &str = r#"
import math

def compute():
    """Consistent CPU-bound computation"""
    result = 0.0
    for i in range(1000):
        result += math.sqrt(float(i + 1))
    return result

def level3():
    return compute()

def level2():
    return level3()

def level1():
    return level2()

def main_loop():
    """Deterministic main loop with consistent call depth"""
    while True:
        level1()

if __name__ == "__main__":
    main_loop()
"#;

/// Deep recursive call stack with 900+ frames (factorial)
const SCRIPT_DEEP_STACK: &str = r"
import time

def factorial(n):
    if n <= 1:
        time.sleep(10000)
        return 1
    return n * factorial(n-1)

factorial(900)
";

/// Fixed number of threads doing consistent CPU work (no random, no dynamic threading)
const SCRIPT_MANY_THREADS: &str = r#"
import threading
import math

NUM_THREADS = 20

def cpu_work():
    """Deterministic CPU-intensive computation"""
    result = 0.0
    for i in range(5000):
        result += math.sqrt(float(i + 1)) * math.sin(float(i))
    return result

def thread_workload():
    """Each thread runs the same deterministic loop"""
    while True:
        cpu_work()

def create_threads(n):
    """Create n threads doing identical workloads"""
    threads = []
    for _ in range(n):
        t = threading.Thread(target=thread_workload, daemon=True)
        t.start()
        threads.append(t)
    return threads

# Create fixed number of threads
threads = create_threads(NUM_THREADS)

# Main thread also does work
while True:
    cpu_work()
"#;

/// Configuration for fixture spawn (non-native benchmarks only)
#[derive(Clone, Copy, Default)]
struct FixtureConfig {
    blocking: bool,
}

impl FixtureConfig {
    fn blocking() -> Self {
        Self { blocking: true }
    }
}

/// Manages a Python subprocess for benchmarking
struct PythonFixture {
    child: Child,
    pid: i32,
    unwinder: Option<InitializedPythonUnwinder>,
}

impl PythonFixture {
    /// Spawn a Python subprocess running the given script
    fn spawn(script: &str) -> Self {
        Self::spawn_with_config(script, FixtureConfig::default())
    }

    /// Spawn a Python subprocess with specific configuration
    fn spawn_with_config(script: &str, config: FixtureConfig) -> Self {
        let python = python_path();
        let child = Command::new(&python)
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("Failed to spawn Python process at '{python}': {e}"));

        // process::id() returns u32 but Unix PIDs are i32; safe for valid PIDs
        let pid = child.id() as i32;

        // Wait for Python to initialize
        std::thread::sleep(Duration::from_millis(200));

        // Retry loop for PythonUnwinder creation with exponential backoff
        let unwinder = Self::create_unwinder_with_retry(pid, config)
            .expect("Failed to create PythonUnwinder after retries");

        Self {
            child,
            pid,
            unwinder: Some(unwinder),
        }
    }

    fn create_unwinder_with_retry(
        pid: i32,
        config: FixtureConfig,
    ) -> Result<InitializedPythonUnwinder, String> {
        let mut delay = Duration::from_millis(50);
        let max_attempts = 10;

        for attempt in 0..max_attempts {
            match PythonUnwinder::new(pid) {
                Ok(mut unwinder) => {
                    if config.blocking {
                        unwinder.apply_config(UnwinderConfig {
                            profiling: ProfilingConfig {
                                blocking: true,
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    unwinder.enable_frame_cache();
                    return unwinder
                        .init(chronon::ThreadSelection::AllThreads)
                        .map_err(|e| format!("Failed to init unwinder: {e}"));
                }
                Err(e) => {
                    if attempt == max_attempts - 1 {
                        return Err(format!(
                            "Failed to create PythonUnwinder after {max_attempts} attempts: {e}"
                        ));
                    }
                    std::thread::sleep(delay);
                    delay *= 2; // Exponential backoff
                }
            }
        }

        Err("Unexpected: retry loop completed without result".to_string())
    }

    /// Get a mutable reference to the unwinder for benchmarking
    fn unwinder(&mut self) -> &mut InitializedPythonUnwinder {
        self.unwinder
            .as_mut()
            .expect("unwinder must exist while fixture is alive")
    }
}

impl Drop for PythonFixture {
    fn drop(&mut self) {
        // Drop unwinder first so ptrace/thread suspension state is fully cleaned up.
        let _ = self.unwinder.take();

        // Send SIGTERM first for graceful shutdown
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

        // Then force kill if still running
        let _ = self.child.kill();
        for _ in 0..50 {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Ok(Some(_)) | Err(_) => return,
            }
        }

        // Last-resort kill by PID; avoid a blocking wait in fixture teardown.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
    }
}

/// Manages a Python subprocess for native unwinding benchmarks.
/// Uses `HybridUnwinder` which has proper native stack capture support.
struct HybridFixture {
    child: Child,
    pid: i32,
    unwinder: Option<InitializedHybridUnwinder>,
}

impl HybridFixture {
    /// Spawn a Python subprocess with native unwinding support
    fn spawn(script: &str, symbolize: bool) -> Self {
        let python = python_path();
        let child = Command::new(&python)
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("Failed to spawn Python process at '{python}': {e}"));

        // process::id() returns u32 but Unix PIDs are i32; safe for valid PIDs
        let pid = child.id() as i32;

        // Wait for Python to initialize
        std::thread::sleep(Duration::from_millis(200));

        // Retry loop for HybridUnwinder creation with exponential backoff
        let unwinder = Self::create_unwinder_with_retry(pid, symbolize)
            .expect("Failed to create HybridUnwinder after retries");

        Self {
            child,
            pid,
            unwinder: Some(unwinder),
        }
    }

    fn create_unwinder_with_retry(
        pid: i32,
        symbolize: bool,
    ) -> Result<InitializedHybridUnwinder, String> {
        let mut delay = Duration::from_millis(50);
        let max_attempts = 10;

        for attempt in 0..max_attempts {
            let config = UnwinderConfig {
                native: NativeUnwindConfig {
                    enabled: true,
                    symbolize,
                    ..Default::default()
                },
                ..Default::default()
            };
            match HybridUnwinder::attach_with_config(pid, config) {
                Ok(unwinder) => {
                    return unwinder
                        .init(chronon::ThreadSelection::AllThreads)
                        .map_err(|e| format!("Failed to init unwinder: {e}"));
                }
                Err(e) => {
                    if attempt == max_attempts - 1 {
                        return Err(format!(
                            "Failed to create HybridUnwinder after {max_attempts} attempts: {e}"
                        ));
                    }
                    std::thread::sleep(delay);
                    delay *= 2; // Exponential backoff
                }
            }
        }

        Err("Unexpected: retry loop completed without result".to_string())
    }

    /// Get a mutable reference to the unwinder for benchmarking
    fn unwinder(&mut self) -> &mut InitializedHybridUnwinder {
        self.unwinder
            .as_mut()
            .expect("unwinder must exist while fixture is alive")
    }
}

impl Drop for HybridFixture {
    fn drop(&mut self) {
        // Drop unwinder first so ptrace/thread suspension state is fully cleaned up.
        let _ = self.unwinder.take();

        // Send SIGTERM first for graceful shutdown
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

        // Then force kill if still running
        let _ = self.child.kill();
        for _ in 0..50 {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Ok(Some(_)) | Err(_) => return,
            }
        }

        // Last-resort kill by PID; avoid a blocking wait in fixture teardown.
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
    }
}

//
// Configuration notes:
// - sample_count=500: More samples for statistical stability
// - sample_size=10: Multiple iterations per sample to amortize overhead
// - min_time=2s: Ensures enough data for stable results
// - skip_ext_time=true: Excludes setup/teardown noise from measurements

/// Benchmark: Basic workload with frame caching enabled
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn basic_workload(bencher: Bencher) {
    let mut fixture = PythonFixture::spawn(SCRIPT_BASIC);

    // Warmup: prime the cache and stabilize measurements
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Deep recursive call stack (900+ frames)
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn deep_stack(bencher: Bencher) {
    let mut fixture = PythonFixture::spawn(SCRIPT_DEEP_STACK);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Many threads (fixed 20 threads doing CPU work)
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn many_threads(bencher: Bencher) {
    let mut fixture = PythonFixture::spawn(SCRIPT_MANY_THREADS);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Basic workload without frame caching
/// Note: Frame caching is now enabled during fixture creation, so this
/// benchmark effectively tests with caching enabled.
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn basic_no_cache(bencher: Bencher) {
    let mut fixture = PythonFixture::spawn(SCRIPT_BASIC);

    // Warmup (even without cache, warms up other code paths)
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Basic workload with warm cache (pre-warmed with 100 iterations)
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn basic_warm_cache(bencher: Bencher) {
    let mut fixture = PythonFixture::spawn(SCRIPT_BASIC);

    // Extra warmup for this benchmark since it's testing warm cache performance
    for _ in 0..200 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Many threads, only sample GIL-holding thread
/// Note: Uses default config now (`OnlyActive` requires special handling)
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn many_threads_active_only(bencher: Bencher) {
    let mut fixture = PythonFixture::spawn(SCRIPT_MANY_THREADS);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Basic workload with blocking mode (suspends target during sampling)
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn basic_workload_blocking(bencher: Bencher) {
    let mut fixture = PythonFixture::spawn_with_config(SCRIPT_BASIC, FixtureConfig::blocking());

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Deep stack with blocking mode
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn deep_stack_blocking(bencher: Bencher) {
    let mut fixture =
        PythonFixture::spawn_with_config(SCRIPT_DEEP_STACK, FixtureConfig::blocking());

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Many threads with blocking mode
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn many_threads_blocking(bencher: Bencher) {
    let mut fixture =
        PythonFixture::spawn_with_config(SCRIPT_MANY_THREADS, FixtureConfig::blocking());

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Many threads with blocking mode, only active thread
/// Note: Uses default config now (active-only requires special handling)
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn many_threads_active_only_blocking(bencher: Bencher) {
    let mut fixture =
        PythonFixture::spawn_with_config(SCRIPT_MANY_THREADS, FixtureConfig::blocking());

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

// Native Mode Benchmarks (hybrid Python + C stacks)
// These use HybridUnwinder which has proper native stack capture support

/// Benchmark: Basic workload with native stack unwinding
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn basic_workload_native(bencher: Bencher) {
    let mut fixture = HybridFixture::spawn(SCRIPT_BASIC, true);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Deep stack with native stack unwinding
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn deep_stack_native(bencher: Bencher) {
    let mut fixture = HybridFixture::spawn(SCRIPT_DEEP_STACK, true);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Many threads with native stack unwinding
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn many_threads_native(bencher: Bencher) {
    let mut fixture = HybridFixture::spawn(SCRIPT_MANY_THREADS, true);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Many threads with native stack unwinding, only active thread
/// Note: Uses default config now (active-only requires special handling)
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn many_threads_active_only_native(bencher: Bencher) {
    let mut fixture = HybridFixture::spawn(SCRIPT_MANY_THREADS, true);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

// Native Mode Benchmarks without Symbolization (raw unwinding performance)
// These measure pure DWARF unwinding without symbol resolution overhead

/// Benchmark: Basic workload with native stack unwinding, no symbolization
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn basic_workload_native_no_symbolize(bencher: Bencher) {
    let mut fixture = HybridFixture::spawn(SCRIPT_BASIC, false);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Deep stack with native stack unwinding, no symbolization
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn deep_stack_native_no_symbolize(bencher: Bencher) {
    let mut fixture = HybridFixture::spawn(SCRIPT_DEEP_STACK, false);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

/// Benchmark: Many threads with native stack unwinding, no symbolization
#[divan::bench(
    sample_count = 500,
    sample_size = 10,
    min_time = 2,
    skip_ext_time = true
)]
fn many_threads_native_no_symbolize(bencher: Bencher) {
    let mut fixture = HybridFixture::spawn(SCRIPT_MANY_THREADS, false);

    // Warmup
    for _ in 0..50 {
        let _ = fixture.unwinder().get_stack_trace();
    }

    bencher
        .counter(divan::counter::ItemsCount::new(1u32))
        .bench_local(|| black_box(fixture.unwinder().get_stack_trace()));
}

fn main() {
    // Check for required environment variable before running any benchmarks
    if std::env::var("CHRONON_BENCH_PYTHON").is_err() {
        eprintln!();
        eprintln!("\x1b[1;31mError: CHRONON_BENCH_PYTHON environment variable not set\x1b[0m");
        eprintln!();
        eprintln!(
            "These benchmarks require a Python 3.15+ interpreter with remote debugging support."
        );
        eprintln!();
        eprintln!("\x1b[1mUsage:\x1b[0m");
        eprintln!("  CHRONON_BENCH_PYTHON=/path/to/python3.15 cargo bench");
        eprintln!();
        eprintln!("\x1b[1mExample:\x1b[0m");
        eprintln!("  CHRONON_BENCH_PYTHON=~/.pyenv/versions/3.15.0a0/bin/python cargo bench");
        eprintln!("  CHRONON_BENCH_PYTHON=$(which python3.15) cargo bench");
        eprintln!();
        std::process::exit(1);
    }

    divan::main();
}

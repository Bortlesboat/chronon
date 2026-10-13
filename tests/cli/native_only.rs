//! Integration tests for native-only profiling of non-Python processes.
//!
//! Verifies that chronon can profile arbitrary native processes (C, C++, Rust)
//! when no Python runtime is detected, and that the unwinding and symbolization
//! produce correct frame data: resolved function names, source file paths,
//! line numbers, and valid call chains.
//!
//! These tests verify the frame structures fed to collectors, not the collector
//! output format itself.
//!
//! ## Running Tests
//!
//! ```bash
//! cargo build
//! cargo test --test cli native_only::
//! ```
use crate::common;
#[cfg(target_os = "linux")]
use crate::core_file;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use tempfile::{NamedTempFile, TempDir};

use common::{read_json_file, run_chronon};
#[cfg(target_os = "linux")]
use core_file::generate_core_file;

#[derive(Debug, Clone)]
struct Frame {
    name: String,
    file: String,
    line: Option<i64>,
}

/// Extract all frames from a speedscope JSON profile.
/// Panics if the frames array is missing, empty, or contains frames without names.
fn extract_frames(json: &serde_json::Value) -> Vec<Frame> {
    let frames_arr = json
        .pointer("/shared/frames")
        .and_then(|v| v.as_array())
        .expect("speedscope JSON missing /shared/frames");

    assert!(
        !frames_arr.is_empty(),
        "speedscope JSON has empty /shared/frames array — profiler produced no frame definitions"
    );

    frames_arr
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let name = f
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| panic!("Frame {i} has no 'name' field: {f}"))
                .to_string();
            Frame {
                name,
                file: f
                    .get("file")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                line: f.get("line").and_then(serde_json::Value::as_i64),
            }
        })
        .collect()
}

/// Extract all sample stacks from all speedscope profiles.
/// Each sample is a Vec of frame indices representing a stack.
/// Panics if no profile has any samples.
fn extract_samples(json: &serde_json::Value) -> Vec<Vec<usize>> {
    let profiles = json
        .get("profiles")
        .and_then(|v| v.as_array())
        .expect("speedscope JSON missing /profiles");
    assert!(!profiles.is_empty(), "speedscope JSON has empty /profiles");

    let mut samples = Vec::new();
    for (profile_idx, profile) in profiles.iter().enumerate() {
        let samples_arr = profile
            .get("samples")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| panic!("speedscope profile {profile_idx} missing samples"));

        for (sample_idx, sample) in samples_arr.iter().enumerate() {
            let arr = sample.as_array().unwrap_or_else(|| {
                panic!("Profile {profile_idx}, sample {sample_idx} is not an array: {sample}")
            });
            let stack: Vec<usize> = arr
                .iter()
                .map(|v| {
                    v.as_u64().unwrap_or_else(|| {
                        panic!(
                            "Non-integer frame index in profile {profile_idx}, sample {sample_idx}: {v}"
                        )
                    }) as usize
                })
                .collect();
            assert!(
                !stack.is_empty(),
                "Profile {profile_idx}, sample {sample_idx} has zero frames"
            );
            samples.push(stack);
        }
    }

    assert!(
        !samples.is_empty(),
        "All profiles have empty /samples arrays — profiler collected zero samples"
    );

    samples
}

/// Assert that every function name in `expected` appears in at least one frame.
/// Uses substring matching to handle mangling and module prefixes.
fn assert_symbols_resolved(frames: &[Frame], expected: &[&str]) {
    let frame_names: Vec<&str> = frames.iter().map(|f| f.name.as_str()).collect();

    for name in expected {
        assert!(
            frame_names.iter().any(|f| f.contains(name)),
            "Expected function '{name}' not found in resolved frames.\nAll frames: {frame_names:#?}"
        );
    }
}

/// Assert that every function in `expected` has a resolved, positive line number.
fn assert_has_line_numbers(frames: &[Frame], expected: &[&str]) {
    for name in expected {
        let matching: Vec<&Frame> = frames.iter().filter(|f| f.name.contains(name)).collect();
        assert!(
            !matching.is_empty(),
            "Function '{name}' not found in frames for line number check"
        );
        let has_line = matching.iter().any(|f| f.line.is_some_and(|l| l > 0));
        assert!(
            has_line,
            "Function '{name}' should have a positive line number.\nMatching frames: {matching:#?}"
        );
    }
}

/// Assert that every function in `expected` has a non-empty source file name.
/// We only check non-empty because some symbol sources may report just a basename (e.g. "fixture")
/// depending on how the binary was compiled and what DWARF info is available.
fn assert_has_source_files(frames: &[Frame], expected: &[&str]) {
    for name in expected {
        let matching: Vec<&Frame> = frames.iter().filter(|f| f.name.contains(name)).collect();
        assert!(
            !matching.is_empty(),
            "Function '{name}' not found in frames for source file check"
        );
        let has_file = matching.iter().any(|f| !f.file.is_empty());
        assert!(
            has_file,
            "Function '{name}' should have a non-empty source file.\n\
             Matching frames: {matching:#?}"
        );
    }
}

/// Assert that a call chain appears in at least one sample.
/// `chain` is ordered outermost-to-innermost, e.g. `["main", "compute", "inner_loop"]`.
/// Checks that the elements appear in order (not necessarily adjacent) in a sample.
/// Panics if any sample contains an out-of-bounds frame index.
fn assert_call_chain(samples: &[Vec<usize>], frames: &[Frame], chain: &[&str]) {
    assert!(!chain.is_empty(), "Call chain must not be empty");

    let resolve = |sample: &[usize]| -> Vec<&str> {
        sample
            .iter()
            .map(|&idx| {
                assert!(
                    idx < frames.len(),
                    "Sample contains out-of-bounds frame index {idx} (only {} frames exist)",
                    frames.len()
                );
                frames[idx].name.as_str()
            })
            .collect()
    };

    let found = samples.iter().any(|sample| {
        let sample_names = resolve(sample);
        chain_appears_in_order(chain, &sample_names)
    });

    if !found {
        let all_stacks: Vec<Vec<&str>> = samples.iter().take(5).map(|s| resolve(s)).collect();
        panic!(
            "Call chain {:?} not found in any sample.\nFirst {} sample stacks: {:#?}",
            chain,
            all_stacks.len(),
            all_stacks
        );
    }
}

/// Check if `chain` elements appear in order (subsequence) within `stack`.
fn chain_appears_in_order(chain: &[&str], stack: &[&str]) -> bool {
    let mut chain_idx = 0;
    for name in stack {
        if chain_idx < chain.len() && name.contains(chain[chain_idx]) {
            chain_idx += 1;
        }
    }
    chain_idx == chain.len()
}

fn logical_sample_count(json: &serde_json::Value) -> usize {
    let profiles = json
        .get("profiles")
        .and_then(|v| v.as_array())
        .expect("speedscope JSON missing /profiles");
    assert!(!profiles.is_empty(), "speedscope JSON has empty /profiles");

    fn gcd(mut a: u64, mut b: u64) -> u64 {
        while b != 0 {
            let tmp = b;
            b = a % b;
            a = tmp;
        }
        a
    }

    let mut total = 0u64;
    let mut weight_gcd = 0u64;

    for (profile_idx, profile) in profiles.iter().enumerate() {
        let weights = profile
            .get("weights")
            .and_then(serde_json::Value::as_array)
            .unwrap_or_else(|| panic!("speedscope profile {profile_idx} missing weights"));

        for (weight_idx, weight) in weights.iter().enumerate() {
            let weight_us = weight.as_u64().unwrap_or_else(|| {
                panic!("Weight {weight_idx} in profile {profile_idx} is not an integer: {weight}")
            });
            assert!(
                weight_us > 0,
                "Weight {weight_idx} in profile {profile_idx} must be positive"
            );
            total = total.saturating_add(weight_us);
            weight_gcd = if weight_gcd == 0 {
                weight_us
            } else {
                gcd(weight_gcd, weight_us)
            };
        }
    }

    assert!(weight_gcd > 0, "at least one positive weight is required");
    (total / weight_gcd) as usize
}

fn assert_minimum_samples(logical_sample_count: usize, min: usize) {
    assert!(
        logical_sample_count >= min,
        "Expected at least {} samples, got {}",
        min,
        logical_sample_count
    );
}

const MIN_SAMPLES: usize = 1;
const MAX_RETRIES: usize = 1;

#[cfg(target_os = "linux")]
fn record_until(
    args: &[&str],
    ready: impl FnOnce(Option<&Path>),
) -> (std::process::ExitStatus, String) {
    use common::ChildWaitTimeout;
    use std::io::Write;
    let directory = TempDir::new().unwrap();
    let control = directory.path().join("control.sock");
    let diagnostics = NamedTempFile::new().unwrap();
    let timeout = Duration::from_secs(30);
    let mut command = Command::new(common::chronon_binary_path());
    command.args(args);
    // The perf recorder does not support control sockets.
    let controlled = !args.contains(&"--perf");
    if controlled {
        command
            .args(["-d", "0", "--control"])
            .arg(format!("unix:{}", control.display()));
    } else {
        command.args(["-d", "5"]);
    }
    let mut child = scopeguard::guard(
        command
            .stdout(diagnostics.as_file().try_clone().unwrap())
            .stderr(diagnostics.as_file().try_clone().unwrap())
            .spawn()
            .unwrap(),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );
    let started = Instant::now();
    while controlled && !control.exists() && child.try_wait().unwrap().is_none() {
        assert!(
            started.elapsed() < timeout,
            "recorder did not open its control socket"
        );
        std::thread::sleep(common::CONTROL_POLL_INTERVAL);
    }
    if !controlled {
        ready(None);
    } else if control.exists() {
        ready(Some(&control));
        std::os::unix::net::UnixStream::connect(&control)
            .unwrap()
            .write_all(b"stop\n")
            .unwrap();
    }
    let status = child.wait_timeout(timeout).unwrap();
    let text = std::fs::read_to_string(diagnostics.path()).unwrap();
    let status = status.unwrap_or_else(|| panic!("recorder timed out: {text}"));
    (status, text)
}

#[cfg(target_os = "linux")]
fn wait_for_profile_sample(control: &Path, names: &[&str]) {
    use std::io::Write;
    let timeout = Duration::from_secs(30);
    let started = Instant::now();
    let stream = common::connect_unix_with_retry(control, timeout, "profile readiness");
    stream
        .set_read_timeout(Some(common::CONTROL_POLL_INTERVAL))
        .unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        reader.get_mut().write_all(b"snapshot\n").unwrap();
        let mut reply = String::new();
        common::read_line_with_timeout(
            &mut reader,
            &mut reply,
            timeout.saturating_sub(started.elapsed()),
            "profile snapshot",
        );
        assert!(
            reply.starts_with("ok snapshot")
                || reply.trim() == "err snapshot no samples collected yet",
            "{reply}"
        );
        if reply.strip_prefix("ok snapshot ").is_some_and(|path| {
            if let Ok(reader) =
                chronon_formats::collectors::binary_format::ProfileReader::open(path.trim())
            {
                let mut samples = reader.samples().unwrap();
                while let Some(sample) = samples.next_sample() {
                    let sample = sample.unwrap();
                    if names.iter().all(|name| {
                        super::commands::binary_sample_has_function(&reader, &sample, name)
                    }) {
                        return true;
                    }
                }
                return false;
            }
            std::fs::read_to_string(path.trim()).is_ok_and(|text| {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                    let frames = extract_frames(&json);
                    extract_samples(&json).iter().any(|sample| {
                        names
                            .iter()
                            .all(|name| sample.iter().any(|&i| frames[i].name.contains(name)))
                    })
                } else {
                    text.lines()
                        .any(|line| names.iter().all(|name| line.contains(name)))
                }
            })
        }) {
            return;
        }
        assert!(
            started.elapsed() < timeout,
            "missing frames {names:?}: {reply}"
        );
        std::thread::sleep(common::CONTROL_POLL_INTERVAL);
    }
}

fn retry_profile<F>(mut run_profile: F) -> (Vec<Frame>, Vec<Vec<usize>>, usize)
where
    F: FnMut() -> (NamedTempFile, std::process::Output),
{
    for attempt in 0..MAX_RETRIES {
        let (temp_file, output) = run_profile();
        let output_path = temp_file.path().to_string_lossy().to_string();
        assert!(
            output.status.success(),
            "Profile failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let json = read_json_file(&output_path);
        let frames = extract_frames(&json);
        let samples = extract_samples(&json);
        let logical_count = logical_sample_count(&json);

        if logical_count >= MIN_SAMPLES || attempt == MAX_RETRIES - 1 {
            return (frames, samples, logical_count);
        }
    }
    unreachable!()
}

fn profile_pid(pid: i32, duration: &str) -> (Vec<Frame>, Vec<Vec<usize>>, usize) {
    profile_pid_with_mode(pid, duration, None)
}

fn profile_pid_with_mode(
    pid: i32,
    duration: &str,
    mode: Option<&str>,
) -> (Vec<Frame>, Vec<Vec<usize>>, usize) {
    let pid_str = pid.to_string();

    retry_profile(|| {
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let mut args = vec![
            "run",
            "-p",
            pid_str.as_str(),
            "--native-only",
            "-f",
            "speedscope",
            "-o",
            &output_path,
            "-d",
            duration,
        ];
        if let Some(m) = mode {
            args.push("--mode");
            args.push(m);
        }

        let output = run_chronon(&args);
        (temp_file, output)
    })
}

fn spawn_and_profile(bin_path: &Path, native_only: bool) -> (Vec<Frame>, Vec<Vec<usize>>, usize) {
    retry_profile(|| {
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let flag = if native_only {
            "--native-only"
        } else {
            "--native"
        };
        let output = run_chronon(&[
            "run",
            "--startup-timeout",
            "10s",
            flag,
            "-f",
            "speedscope",
            "-o",
            &output_path,
            "--",
            bin_path.to_str().unwrap(),
        ]);
        (temp_file, output)
    })
}

fn compile_c_fixture(dir: &Path, name: &str, source: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}.c"));
    let bin_path = dir.join(format!("chronon-test-{name}"));
    std::fs::write(&src_path, source).expect("Failed to write C source");

    let output = Command::new("cc")
        .args([
            "-g",
            "-O0",
            "-pthread",
            "-o",
            bin_path.to_str().unwrap(),
            src_path.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run cc");

    assert!(
        output.status.success(),
        "C compilation failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    bin_path
}

fn compile_cpp_fixture(dir: &Path, name: &str, source: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}.cpp"));
    let bin_path = dir.join(format!("chronon-test-{name}"));
    std::fs::write(&src_path, source).expect("Failed to write C++ source");

    let output = Command::new("c++")
        .args([
            "-g",
            "-O0",
            "-std=c++17",
            "-pthread",
            "-o",
            bin_path.to_str().unwrap(),
            src_path.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run c++");

    assert!(
        output.status.success(),
        "C++ compilation failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    bin_path
}

fn compile_rust_fixture(dir: &Path, name: &str, source: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}.rs"));
    let bin_path = dir.join(format!("chronon-test-{name}"));
    std::fs::write(&src_path, source).expect("Failed to write Rust source");

    let output = Command::new("rustc")
        .args([
            "-g",
            "-C",
            "opt-level=0",
            "-o",
            bin_path.to_str().unwrap(),
            src_path.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run rustc");

    assert!(
        output.status.success(),
        "Rust compilation failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    bin_path
}

struct NativeFixture {
    child: Child,
    pid: i32,
    _temp_dir: TempDir,
    _stdout: BufReader<std::process::ChildStdout>,
}

impl NativeFixture {
    fn spawn_c(source: &str) -> Self {
        let temp_dir = common::native_fixture_build_dir();
        let bin_path = compile_c_fixture(temp_dir.path(), "fixture", source);
        Self::spawn_binary(&bin_path, temp_dir)
    }

    fn spawn_cpp(source: &str) -> Self {
        let temp_dir = common::native_fixture_build_dir();
        let bin_path = compile_cpp_fixture(temp_dir.path(), "fixture_cpp", source);
        Self::spawn_binary(&bin_path, temp_dir)
    }

    fn spawn_rust(source: &str) -> Self {
        let temp_dir = common::native_fixture_build_dir();
        let bin_path = compile_rust_fixture(temp_dir.path(), "fixture_rust", source);
        Self::spawn_binary(&bin_path, temp_dir)
    }

    fn spawn_binary(bin_path: &PathBuf, temp_dir: TempDir) -> Self {
        let mut child = Command::new(bin_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|e| panic!("Failed to spawn {}: {e}", bin_path.display()));
        let pid = child.id() as i32;

        let stdout = child.stdout.take().expect("No stdout");
        let mut reader = BufReader::new(stdout);
        let mut got_ready = false;
        for line in (&mut reader).lines() {
            let line = line.expect("Failed to read line from fixture");
            if line.split_whitespace().next() == Some("ready") {
                got_ready = true;
                break;
            }
        }
        assert!(got_ready, "Fixture did not print 'ready'");

        Self {
            child,
            pid,
            _temp_dir: temp_dir,
            _stdout: reader,
        }
    }

    fn pid(&self) -> i32 {
        self.pid
    }
}

impl Drop for NativeFixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn native_fixture_cleanup_preserves_a_reused_pid_after_wait() {
    use std::io::Write;

    let mut fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);
    fixture.child.kill().unwrap();
    fixture.child.wait().unwrap();

    let mut replacement = Command::new("/bin/sh")
        .args(["-c", "read line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // Model PID reuse after the fixture has reaped its child.
    fixture.pid = replacement.id() as i32;
    drop(fixture);

    let released = replacement.stdin.take().unwrap().write_all(b"release\n");
    let status = replacement.wait().unwrap();
    assert!(released.is_ok(), "Replacement process lost its input pipe");
    assert!(
        status.success(),
        "Fixture cleanup killed the replacement: {status}"
    );
}

const C_SINGLE_THREAD: &str = r#"
#include <stdio.h>
#include <stdlib.h>

volatile int keep_running = 1;

void inner_loop(void) {
    volatile int x = 0;
    while (keep_running) { x++; }
}

void compute(void) {
    inner_loop();
}

int main(void) {
    printf("ready\n");
    fflush(stdout);
    compute();
    return 0;
}
"#;

// Let the workload define its lifetime after it reaches main. A profiler
// deadline starting before main can expire in dyld initialization under load.
const C_SPAWN_UNTIL_EXIT: &str = r#"
#include <signal.h>
#include <stdio.h>
#include <unistd.h>

static volatile sig_atomic_t keep_running = 1;
static void stop_work(int signum) {
    (void)signum;
    keep_running = 0;
}
void inner_loop(void) {
    volatile unsigned x = 0;
    while (keep_running) { x++; }
}
void compute(void) { inner_loop(); }
int main(void) {
    signal(SIGALRM, stop_work);
    alarm(3);
    printf("ready\n");
    fflush(stdout);
    compute();
    return 0;
}
"#;

const C_MULTI_THREAD: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <pthread.h>
#include <unistd.h>

volatile int keep_running = 1;

void* worker_a(void* arg) {
    (void)arg;
    volatile int x = 0;
    while (keep_running) { x++; }
    return NULL;
}

void* worker_b(void* arg) {
    (void)arg;
    volatile int y = 0;
    while (keep_running) { y++; }
    return NULL;
}

int main(void) {
    pthread_t t1, t2;
    pthread_create(&t1, NULL, worker_a, NULL);
    pthread_create(&t2, NULL, worker_b, NULL);
    printf("ready\n");
    fflush(stdout);
    pthread_join(t1, NULL);
    return 0;
}
"#;

const CPP_SINGLE_THREAD: &str = r#"
#include <cstdio>
#include <atomic>

std::atomic<bool> keep_running{true};

void inner_work() {
    volatile int x = 0;
    while (keep_running.load(std::memory_order_relaxed)) { x++; }
}

class Processor {
public:
    void run() { inner_work(); }
};

int main() {
    std::printf("ready\n");
    std::fflush(stdout);
    Processor p;
    p.run();
    return 0;
}
"#;

const CPP_MULTI_THREAD: &str = r#"
#include <cstdio>
#include <atomic>
#include <thread>

std::atomic<bool> keep_running{true};

class Worker {
public:
    explicit Worker(int id) : id_(id) {}
    void operator()() {
        volatile int x = 0;
        while (keep_running.load(std::memory_order_relaxed)) { x++; }
    }
private:
    int id_;
};

int main() {
    Worker w1(1), w2(2);
    std::thread t1(w1);
    std::thread t2(w2);
    std::printf("ready\n");
    std::fflush(stdout);
    t1.join();
    return 0;
}
"#;

const RUST_SINGLE_THREAD: &str = r#"
use std::hint::black_box;

fn inner_loop() {
    let mut x: u64 = 0;
    loop {
        x = x.wrapping_add(1);
        black_box(x);
    }
}

fn compute() {
    inner_loop();
}

fn main() {
    println!("ready");
    compute();
}
"#;

const RUST_MULTI_THREAD: &str = r#"
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn worker_loop(running: &AtomicBool) {
    let mut x: u64 = 0;
    while running.load(Ordering::Relaxed) {
        x = x.wrapping_add(1);
        black_box(x);
    }
}

fn main() {
    let running = Arc::new(AtomicBool::new(true));
    let r1 = running.clone();
    let r2 = running.clone();

    let t1 = std::thread::Builder::new()
        .name("worker_alpha".into())
        .spawn(move || worker_loop(&r1))
        .unwrap();
    let t2 = std::thread::Builder::new()
        .name("worker_beta".into())
        .spawn(move || worker_loop(&r2))
        .unwrap();

    println!("ready");
    t1.join().unwrap();
    t2.join().unwrap();
}
"#;

#[cfg(target_os = "linux")]
mod core_dump {
    use super::*;

    #[test]
    fn test_native_only_supports_non_python_core_files() {
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);
        let Some((_core_dir, core_path)) = generate_core_file(fixture.pid()) else {
            eprintln!(
                "Skipping test_native_only_supports_non_python_core_files: gcore not available"
            );
            return;
        };

        let output = run_chronon(&[
            "dump",
            "--core",
            core_path.to_str().unwrap(),
            "--native-only",
            "--no-source",
        ]);

        assert!(
            output.status.success(),
            "dump --core --native-only failed with status {:?}\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("inner_loop")
                || combined.contains("compute")
                || combined.contains("main"),
            "Expected native frames from the non-Python core dump.\nGot: {combined}",
        );
        assert!(
            !combined.contains("only supported for live processes"),
            "Old core-file restriction should be removed.\nGot: {combined}",
        );
    }
}

mod c_frames {
    use super::*;

    #[test]
    fn test_single_thread_symbols_and_call_chain() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let (frames, samples, logical_samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "compute", "inner_loop"];
        assert_symbols_resolved(&frames, expected);

        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_call_chain(&samples, &frames, expected);
        assert_minimum_samples(logical_samples, 1);
    }

    #[test]
    fn test_multi_thread_symbols() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_MULTI_THREAD);

        // WHEN
        let (frames, _samples, logical_samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "worker_a", "worker_b"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, &["worker_a", "worker_b"]);
        assert_has_source_files(&frames, &["worker_a", "worker_b"]);
        assert_minimum_samples(logical_samples, 1);
    }
}

mod cpp_frames {
    use super::*;

    #[test]
    fn test_single_thread_symbols_and_call_chain() {
        // GIVEN
        let fixture = NativeFixture::spawn_cpp(CPP_SINGLE_THREAD);

        // WHEN
        let (frames, samples, logical_samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "inner_work"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_symbols_resolved(&frames, &["run"]);
        assert_call_chain(&samples, &frames, &["main", "run", "inner_work"]);
        assert_minimum_samples(logical_samples, 1);
    }

    #[test]
    fn test_multi_thread_symbols() {
        // GIVEN
        let fixture = NativeFixture::spawn_cpp(CPP_MULTI_THREAD);

        // WHEN
        let (frames, _samples, logical_samples) = profile_pid(fixture.pid(), "3");

        // THEN
        assert_symbols_resolved(&frames, &["main", "Worker"]);
        assert_has_line_numbers(&frames, &["Worker"]);
        assert_has_source_files(&frames, &["Worker"]);
        assert_minimum_samples(logical_samples, 1);
    }
}

mod rust_frames {
    use super::*;

    #[test]
    fn test_single_thread_symbols_and_call_chain() {
        // GIVEN
        let fixture = NativeFixture::spawn_rust(RUST_SINGLE_THREAD);

        // WHEN
        let (frames, samples, logical_samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "compute", "inner_loop"];
        assert_symbols_resolved(&frames, expected);

        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_call_chain(&samples, &frames, expected);
        assert_minimum_samples(logical_samples, 1);
    }

    #[test]
    fn test_multi_thread_symbols() {
        // GIVEN
        let fixture = NativeFixture::spawn_rust(RUST_MULTI_THREAD);

        // WHEN
        let (frames, _samples, logical_samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "worker_loop"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, &["worker_loop"]);
        assert_has_source_files(&frames, &["worker_loop"]);
        assert_minimum_samples(logical_samples, 1);
    }
}

mod mode_rejection {
    use super::*;

    #[test]
    fn test_mode_gil_rejected_for_native() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "--mode",
            "gil",
            "-d",
            "1",
        ]);

        // THEN
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("not a python")
                || stderr.contains("not python")
                || stderr.contains("requires a python"),
            "Should explain that gil mode requires Python, got: {stderr}"
        );
    }

    #[test]
    fn test_mode_exception_rejected_for_native() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "--mode",
            "exception",
            "-d",
            "1",
        ]);

        // THEN
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("not a python")
                || stderr.contains("not python")
                || stderr.contains("requires a python"),
            "Should explain that exception mode requires Python, got: {stderr}"
        );
    }

    #[test]
    fn test_mode_wall_allowed_for_native() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let (frames, _samples, logical_samples) =
            profile_pid_with_mode(fixture.pid(), "3", Some("wall"));

        // THEN
        assert_symbols_resolved(&frames, &["inner_loop"]);
        assert_has_line_numbers(&frames, &["inner_loop"]);
        assert_has_source_files(&frames, &["inner_loop"]);
        assert_minimum_samples(logical_samples, 1);
    }

    #[test]
    fn test_mode_cpu_allowed_for_native() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let (frames, _samples, logical_samples) =
            profile_pid_with_mode(fixture.pid(), "3", Some("cpu"));

        // THEN
        assert_symbols_resolved(&frames, &["inner_loop"]);
        assert_has_line_numbers(&frames, &["inner_loop"]);
        assert_has_source_files(&frames, &["inner_loop"]);
        assert_minimum_samples(logical_samples, 1);
    }
}

mod spawn_fallback {
    use super::*;

    #[test]
    fn test_spawn_native_binary_with_symbols() {
        // GIVEN
        let temp_dir = common::native_fixture_build_dir();
        let bin_path = compile_c_fixture(temp_dir.path(), "spawn_fixture", C_SPAWN_UNTIL_EXIT);

        // WHEN
        let (frames, samples, logical_samples) = spawn_and_profile(&bin_path, true);

        // THEN
        let expected = &["main", "compute", "inner_loop"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_call_chain(&samples, &frames, expected);
        assert_minimum_samples(logical_samples, 1);
    }
}

mod native_only_flag {
    use super::*;

    #[test]
    fn test_native_only_rejects_python_modes() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let output = run_chronon(&[
            "run",
            "--native-only",
            "-p",
            &fixture.pid().to_string(),
            "--mode",
            "gil",
            "-d",
            "1",
        ]);

        // THEN
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("--native-only") && stderr.contains("gil"),
            "Should explain that --native-only cannot be used with --mode gil, got: {stderr}"
        );
    }

    #[test]
    fn test_native_only_rejects_exception_mode() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let output = run_chronon(&[
            "run",
            "--native-only",
            "-p",
            &fixture.pid().to_string(),
            "--mode",
            "exception",
            "-d",
            "1",
        ]);

        // THEN
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("--native-only") && stderr.contains("exception"),
            "Should explain that --native-only cannot be used with --mode exception, got: {stderr}"
        );
    }

    #[test]
    fn test_non_python_pid_without_native_fails() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let output = run_chronon(&["run", "-p", &fixture.pid().to_string(), "-d", "1"]);

        // THEN
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("--native") && stderr.contains("--native-only"),
            "Should suggest --native or --native-only, got: {stderr}"
        );
    }

    #[test]
    fn test_spawn_non_python_without_native_fails() {
        // GIVEN
        let temp_dir = common::native_fixture_build_dir();
        let bin_path = compile_c_fixture(temp_dir.path(), "spawn_no_flag", C_SINGLE_THREAD);

        // WHEN
        let output = run_chronon(&["run", "-d", "1", "--", bin_path.to_str().unwrap()]);

        // THEN
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("not a python") && stderr.contains("--native"),
            "Should explain binary is not Python and suggest --native, got: {stderr}"
        );
    }

    #[test]
    fn test_spawn_native_flag_on_non_python_requires_python_process() {
        // GIVEN
        let temp_dir = common::native_fixture_build_dir();
        let bin_path = compile_c_fixture(temp_dir.path(), "spawn_native", C_SINGLE_THREAD);

        // WHEN
        let output = run_chronon(&[
            "run",
            "--native",
            "-f",
            "speedscope",
            "-o",
            temp_dir
                .path()
                .join("out.speedscope.json")
                .to_str()
                .unwrap(),
            "-d",
            "3",
            "--",
            bin_path.to_str().unwrap(),
        ]);

        // THEN
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("requires a python process") && stderr.contains("--native-only"),
            "Should explain that --native now requires Python and suggest --native-only, got: {stderr}"
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod gdb_jit {
    use super::*;

    fn registered_fixture(executable_registry: bool) -> NativeFixture {
        registered_fixture_with_options(executable_registry, &[])
    }

    fn registered_fixture_with_options(
        executable_registry: bool,
        options: &[&str],
    ) -> NativeFixture {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("registry.c");
        std::fs::write(&source, stackpulse::bench_support::GDB_JIT_REGISTRY_SOURCE).unwrap();
        std::fs::write(
            source.with_file_name("leaf.S"),
            stackpulse::bench_support::GDB_JIT_LEAF_SOURCE,
        )
        .unwrap();
        let library = dir.path().join("libLLVM_fixture.so");
        let binary = dir.path().join("jit-fixture");
        let object = dir.path().join("leaf.so");
        let output = Command::new("cc")
            .args(["-shared", "-nostdlib", "-Wl,--no-eh-frame-hdr"])
            .args(options)
            .arg(source.with_file_name("leaf.S"))
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let output = Command::new("cc")
            .args(["-shared", "-fPIC", "-DREGISTRY_LIBRARY", "-o"])
            .arg(&library)
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = Command::new("cc")
            .args(["-g", "-O0", "-fno-omit-frame-pointer", "-rdynamic"])
            .arg(if executable_registry {
                "-DEXECUTABLE_REGISTRY"
            } else {
                "-DNAMED_MAPPING"
            })
            .args(options)
            .arg(format!("-DJIT_OBJECT=\"{}\"", object.display()))
            .arg(format!("-DJIT_LIBRARY=\"{}\"", library.display()))
            .arg(&source)
            .args(["-ldl", "-o"])
            .arg(&binary)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        NativeFixture::spawn_binary(&binary, dir)
    }

    fn check_registered_stack(executable_registry: bool) {
        let fixture = registered_fixture(executable_registry);
        let text = dump_fixture(&fixture);
        assert!(text.contains("Frame 0  registered_leaf"), "{text}");
        assert!(text.contains("Frame 1  jit_caller"), "{text}");
    }

    #[test]
    fn named_mapping_uses_registered_unwind_rules() {
        check_registered_stack(false);
    }

    #[test]
    fn executable_registry_is_not_hidden_by_empty_llvm_registry() {
        check_registered_stack(true);
    }

    fn dump_registered_core(core: &Path, method: &str, max_frames: Option<&str>) -> String {
        let mut args = vec![
            "dump",
            "--core",
            core.to_str().unwrap(),
            "--native-only",
            "--no-source",
            "--lib-method",
            method,
        ];
        if let Some(limit) = max_frames {
            args.extend(["--native-max-frames", limit]);
        }
        let output = run_chronon(&args);
        let text = common::combined_output(&output);
        assert!(output.status.success(), "{method}: {text}");
        text
    }

    fn check_core_registration(executable_registry: bool, options: &[&str]) {
        let mut fixture = registered_fixture_with_options(executable_registry, options);
        let Some((_directory, core)) = generate_core_file(fixture.pid()) else {
            eprintln!("Skipping JIT core check: gcore unavailable");
            return;
        };
        fixture.child.kill().unwrap();
        fixture.child.wait().unwrap();

        for method in ["auto", "rendezvous", "nt-file"] {
            let text = dump_registered_core(&core, method, None);
            assert!(
                text.contains("Frame 0  registered_leaf"),
                "{method}: {text}"
            );
            assert!(text.contains("Frame 1  jit_caller"), "{method}: {text}");
            assert!(text.contains("[jit-"), "{method}: {text}");
        }
    }

    #[test]
    fn core_jit_executable_registry_survives_target_exit() {
        check_core_registration(true, &[]);
    }

    #[test]
    fn core_jit_shared_library_registry_survives_target_exit() {
        check_core_registration(false, &[]);
    }

    #[test]
    fn core_jit_later_executable_section_uses_shared_cfi() {
        check_core_registration(true, &["-DMULTI_SECTION"]);
    }

    #[test]
    fn core_jit_keeps_saved_registration_after_live_replacement() {
        let mut fixture = registered_fixture_with_options(true, &["-DLIFECYCLE"]);
        let Some((_directory, core)) = generate_core_file(fixture.pid()) else {
            eprintln!("Skipping JIT core check: gcore unavailable");
            return;
        };
        change_phase(&mut fixture, libc::SIGUSR2);
        assert!(dump_fixture(&fixture).contains("replacement_jit"));

        let text = dump_registered_core(&core, "auto", None);
        assert!(text.contains("Frame 0  registered_leaf"), "{text}");
        assert!(text.contains("Frame 1  jit_caller"), "{text}");
        assert!(!text.contains("replacement_jit"), "{text}");
    }

    #[test]
    fn core_jit_missing_cfi_preserves_generated_name() {
        let fixture = registered_fixture_with_options(true, &["-DRECOVER_CFI"]);
        let Some((_directory, core)) = generate_core_file(fixture.pid()) else {
            eprintln!("Skipping JIT core check: gcore unavailable");
            return;
        };
        let text = dump_registered_core(&core, "auto", None);
        assert!(text.contains("Frame 0  registered_leaf"), "{text}");
        assert!(!text.contains("jit_caller"), "{text}");
    }

    #[test]
    fn core_jit_frame_limit_preserves_leaf_and_truncation_marker() {
        let fixture = registered_fixture(true);
        let Some((_directory, core)) = generate_core_file(fixture.pid()) else {
            eprintln!("Skipping JIT core check: gcore unavailable");
            return;
        };
        let text = dump_registered_core(&core, "auto", Some("1"));
        assert!(text.contains("Frame 0  registered_leaf"), "{text}");
        assert_eq!(text.matches("<stack truncated>").count(), 1, "{text}");
        assert!(!text.contains("jit_caller"), "{text}");
    }

    #[test]
    fn native_profiling_keeps_registered_caller_chain() {
        let fixture = registered_fixture(true);
        let (frames, samples, _) = profile_pid(fixture.pid(), "1");
        assert_symbols_resolved(&frames, &["registered_leaf", "jit_caller"]);
        assert!(samples.iter().any(|stack| {
            stack
                .iter()
                .any(|&i| frames[i].name.contains("registered_leaf"))
                && stack.iter().any(|&i| frames[i].name.contains("jit_caller"))
        }));
    }

    #[test]
    fn perf_profiling_keeps_registered_caller_chain() {
        let fixture = registered_fixture(true);
        let profile = NamedTempFile::new().unwrap();
        let output = run_chronon(&[
            "run",
            "--perf",
            "-p",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "-f",
            "speedscope",
            "-o",
            profile.path().to_str().unwrap(),
        ]);
        let text = common::combined_output(&output);
        if !output.status.success()
            && (text.contains("Operation not permitted") || text.contains("Permission denied"))
        {
            eprintln!("Skipping perf JIT integration: {text}");
            return;
        }
        assert!(output.status.success(), "{text}");
        let json = read_json_file(profile.path().to_str().unwrap());
        let frames = extract_frames(&json);
        assert_symbols_resolved(&frames, &["registered_leaf", "jit_caller"]);
        assert!(extract_samples(&json).iter().any(|stack| {
            stack
                .iter()
                .any(|&i| frames[i].name.contains("registered_leaf"))
                && stack.iter().any(|&i| frames[i].name.contains("jit_caller"))
        }));
    }

    fn change_phase(fixture: &mut NativeFixture, signal: i32) {
        // SAFETY: The fixture owns this live child and installs both signal handlers.
        assert_eq!(unsafe { libc::kill(fixture.pid(), signal) }, 0);
        let mut changed = String::new();
        fixture._stdout.read_line(&mut changed).unwrap();
        assert_eq!(changed, "changed\n");
    }

    fn dump_fixture(fixture: &NativeFixture) -> String {
        let output = run_chronon(&[
            "dump",
            "--native-only",
            "--blocking",
            "--no-source",
            "--pid",
            &fixture.pid().to_string(),
        ]);
        let text = common::combined_output(&output);
        assert!(output.status.success(), "{text}");
        text
    }

    #[test]
    fn unregister_and_reuse_remove_stale_names_and_restore_the_caller() {
        let mut fixture = registered_fixture_with_options(true, &["-DLIFECYCLE"]);
        assert!(dump_fixture(&fixture).contains("Frame 1  jit_caller"));
        change_phase(&mut fixture, libc::SIGUSR1);
        let removed = dump_fixture(&fixture);
        assert!(!removed.contains("registered_leaf"), "{removed}");
        change_phase(&mut fixture, libc::SIGUSR2);
        let replaced = dump_fixture(&fixture);
        assert!(replaced.contains("Frame 0  replacement_jit"), "{replaced}");
        assert!(replaced.contains("Frame 1  jit_caller"), "{replaced}");
        assert!(!replaced.contains("registered_leaf"), "{replaced}");
    }

    #[test]
    fn later_executable_section_uses_shared_cfi() {
        let fixture = registered_fixture_with_options(true, &["-DMULTI_SECTION"]);
        let text = dump_fixture(&fixture);
        assert!(text.contains("Frame 0  registered_leaf"), "{text}");
        assert!(text.contains("Frame 1  jit_caller"), "{text}");
    }

    /// Keep one recorder alive across a metadata change, then inspect retained samples.
    fn profile_registration_change(mode: &str, recover_cfi: bool) {
        let scenario = if recover_cfi {
            "-DRECOVER_CFI"
        } else {
            "-DLIFECYCLE"
        };
        let mut fixture = registered_fixture_with_options(true, &[scenario]);
        let initial_profile = NamedTempFile::new().unwrap();
        let (status, text) = record_until(
            &[
                "run",
                "--native-only",
                "-p",
                &fixture.pid().to_string(),
                "-f",
                "speedscope",
                "-o",
                initial_profile.path().to_str().unwrap(),
            ],
            |control| wait_for_profile_sample(control.unwrap(), &["registered_leaf"]),
        );
        assert!(status.success(), "{text}");
        let before = std::fs::read_to_string(initial_profile.path()).unwrap();
        assert!(before.contains("registered_leaf"), "{before}");
        if recover_cfi {
            assert!(
                !before.contains("jit_caller"),
                "unreadable CFI unexpectedly recovered the caller: {before}"
            );
        }
        let profile = NamedTempFile::new().unwrap();
        let final_name = if recover_cfi {
            "registered_leaf"
        } else {
            "replacement_jit"
        };
        let (status, text) = record_until(
            &[
                "run",
                mode,
                "-p",
                &fixture.pid().to_string(),
                "-f",
                "speedscope",
                "-o",
                profile.path().to_str().unwrap(),
            ],
            |control| {
                if let Some(control) = control {
                    wait_for_profile_sample(control, &["registered_leaf"]);
                } else {
                    std::thread::sleep(Duration::from_millis(1500));
                }
                change_phase(&mut fixture, libc::SIGUSR2);
                if let Some(control) = control {
                    wait_for_profile_sample(control, &[final_name, "jit_caller"]);
                }
            },
        );
        if mode == "--perf"
            && !status.success()
            && (text.contains("Operation not permitted") || text.contains("Permission denied"))
        {
            eprintln!("Skipping perf JIT integration: {text}");
            return;
        }
        assert!(status.success(), "{text}");
        // The exported profile must retain names from both registration phases.
        fixture.child.kill().unwrap();
        fixture.child.wait().unwrap();
        let json = read_json_file(profile.path().to_str().unwrap());
        let frames = extract_frames(&json);
        let samples = extract_samples(&json);
        let contains =
            |sample: &[usize], name: &str| sample.iter().any(|&i| frames[i].name.contains(name));
        assert!(
            samples
                .iter()
                .any(|sample| contains(sample, "registered_leaf")),
            "initial registration lost: {frames:?}"
        );
        assert!(
            samples
                .iter()
                .any(|sample| contains(sample, final_name) && contains(sample, "jit_caller")),
            "updated CFI/caller missing: {frames:?}"
        );
        if recover_cfi {
            assert!(
                samples
                    .iter()
                    .any(|sample| contains(sample, "registered_leaf")
                        && !contains(sample, "jit_caller")),
                "recording missed the unreadable-CFI phase"
            );
        }
    }

    #[test]
    fn native_recording_preserves_names_across_silent_registration_reuse() {
        profile_registration_change("--native-only", false);
    }

    #[test]
    fn perf_recording_preserves_names_across_silent_registration_reuse() {
        profile_registration_change("--perf", false);
    }

    #[test]
    fn native_recording_recovers_late_cfi_without_losing_symbols() {
        profile_registration_change("--native-only", true);
    }

    #[test]
    fn perf_recording_recovers_late_cfi_without_losing_symbols() {
        profile_registration_change("--perf", true);
    }
}

#[cfg(target_os = "linux")]
#[path = "../common/native_diagnostics.rs"]
mod native_diagnostics;

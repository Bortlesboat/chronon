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
//! cargo test --test test_native_only
//! ```

#![cfg(all(target_os = "linux", feature = "native"))]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use tempfile::{NamedTempFile, TempDir};

fn chronon_binary_path() -> PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_chronon") {
        return PathBuf::from(path);
    }

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let base = PathBuf::from(&manifest_dir);

    let candidates = [
        base.join("target/debug/chronon"),
        base.join("target/release/chronon"),
        base.join("target/llvm-cov-target/debug/chronon"),
        base.join("target/llvm-cov-target/release/chronon"),
    ];

    for path in &candidates {
        if path.exists() {
            return path.clone();
        }
    }

    panic!(
        "Cannot find chronon binary. Set CARGO_BIN_EXE_chronon or build first with `cargo build`.\n\
         Searched: {candidates:?}",
    );
}

fn run_chronon(args: &[&str]) -> Output {
    Command::new(chronon_binary_path())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to execute chronon")
}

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

/// Extract all sample stacks from the first speedscope profile.
/// Each sample is a Vec of frame indices representing a stack.
/// Panics if the samples array is missing or empty.
fn extract_samples(json: &serde_json::Value) -> Vec<Vec<usize>> {
    let samples_arr = json
        .pointer("/profiles/0/samples")
        .and_then(|v| v.as_array())
        .expect("speedscope JSON missing /profiles/0/samples");

    assert!(
        !samples_arr.is_empty(),
        "speedscope JSON has empty /profiles/0/samples — profiler collected zero samples"
    );

    let samples: Vec<Vec<usize>> = samples_arr
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let arr = s
                .as_array()
                .unwrap_or_else(|| panic!("Sample {i} is not an array: {s}"));
            let stack: Vec<usize> = arr
                .iter()
                .map(|v| {
                    v.as_u64()
                        .unwrap_or_else(|| panic!("Non-integer frame index in sample {i}: {v}"))
                        as usize
                })
                .collect();
            assert!(
                !stack.is_empty(),
                "Sample {i} has zero frames — profiler produced an empty stack"
            );
            stack
        })
        .collect();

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
/// We only check non-empty because blazesym may report just a basename (e.g. "fixture")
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

fn assert_minimum_samples(samples: &[Vec<usize>], min: usize) {
    assert!(
        samples.len() >= min,
        "Expected at least {} samples, got {}",
        min,
        samples.len()
    );
}

const MIN_SAMPLES: usize = 3;
const MAX_RETRIES: usize = 3;

fn retry_profile<F>(mut run_profile: F) -> (Vec<Frame>, Vec<Vec<usize>>)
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

        if samples.len() >= MIN_SAMPLES || attempt == MAX_RETRIES - 1 {
            return (frames, samples);
        }
    }
    unreachable!()
}

fn profile_pid(pid: i32, duration: &str) -> (Vec<Frame>, Vec<Vec<usize>>) {
    profile_pid_with_mode(pid, duration, None)
}

fn profile_pid_with_mode(
    pid: i32,
    duration: &str,
    mode: Option<&str>,
) -> (Vec<Frame>, Vec<Vec<usize>>) {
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

fn spawn_and_profile(bin_path: &Path, native_only: bool) -> (Vec<Frame>, Vec<Vec<usize>>) {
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
            flag,
            "-f",
            "speedscope",
            "-o",
            &output_path,
            "-d",
            "3",
            "--",
            bin_path.to_str().unwrap(),
        ]);
        (temp_file, output)
    })
}

fn read_json_file(path: &str) -> serde_json::Value {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read file '{path}': {e}"));
    serde_json::from_str(&content).unwrap_or_else(|e| {
        panic!(
            "Failed to parse JSON: {}\nContent preview: {}",
            e,
            &content[..content.len().min(500)]
        )
    })
}

fn compile_c_fixture(dir: &Path, name: &str, source: &str) -> PathBuf {
    let src_path = dir.join(format!("{name}.c"));
    let bin_path = dir.join(name);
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
    let bin_path = dir.join(name);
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
    let bin_path = dir.join(name);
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
}

impl NativeFixture {
    fn spawn_c(source: &str) -> Self {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let bin_path = compile_c_fixture(temp_dir.path(), "fixture", source);
        Self::spawn_binary(&bin_path, temp_dir)
    }

    fn spawn_cpp(source: &str) -> Self {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let bin_path = compile_cpp_fixture(temp_dir.path(), "fixture_cpp", source);
        Self::spawn_binary(&bin_path, temp_dir)
    }

    fn spawn_rust(source: &str) -> Self {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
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
        let reader = BufReader::new(stdout);
        let mut got_ready = false;
        for line in reader.lines() {
            let line = line.expect("Failed to read line from fixture");
            if line.trim() == "ready" {
                got_ready = true;
                break;
            }
        }
        assert!(got_ready, "Fixture did not print 'ready'");

        Self {
            child,
            pid,
            _temp_dir: temp_dir,
        }
    }

    fn pid(&self) -> i32 {
        self.pid
    }
}

impl Drop for NativeFixture {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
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

mod c_frames {
    use super::*;

    #[test]
    fn test_single_thread_symbols_and_call_chain() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "compute", "inner_loop"];
        assert_symbols_resolved(&frames, expected);

        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_call_chain(&samples, &frames, expected);
        assert_minimum_samples(&samples, 3);
    }

    #[test]
    fn test_multi_thread_symbols() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_MULTI_THREAD);

        // WHEN
        let (frames, samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "worker_a", "worker_b"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, &["worker_a", "worker_b"]);
        assert_has_source_files(&frames, &["worker_a", "worker_b"]);
        assert_minimum_samples(&samples, 3);
    }
}

mod cpp_frames {
    use super::*;

    #[test]
    fn test_single_thread_symbols_and_call_chain() {
        // GIVEN
        let fixture = NativeFixture::spawn_cpp(CPP_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "inner_work"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_symbols_resolved(&frames, &["run"]);
        assert_call_chain(&samples, &frames, &["main", "run", "inner_work"]);
        assert_minimum_samples(&samples, 3);
    }

    #[test]
    fn test_multi_thread_symbols() {
        // GIVEN
        let fixture = NativeFixture::spawn_cpp(CPP_MULTI_THREAD);

        // WHEN
        let (frames, samples) = profile_pid(fixture.pid(), "3");

        // THEN
        assert_symbols_resolved(&frames, &["main", "Worker"]);
        assert_has_line_numbers(&frames, &["Worker"]);
        assert_has_source_files(&frames, &["Worker"]);
        assert_minimum_samples(&samples, 3);
    }
}

mod rust_frames {
    use super::*;

    #[test]
    fn test_single_thread_symbols_and_call_chain() {
        // GIVEN
        let fixture = NativeFixture::spawn_rust(RUST_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "compute", "inner_loop"];
        assert_symbols_resolved(&frames, expected);

        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_call_chain(&samples, &frames, expected);
        assert_minimum_samples(&samples, 3);
    }

    #[test]
    fn test_multi_thread_symbols() {
        // GIVEN
        let fixture = NativeFixture::spawn_rust(RUST_MULTI_THREAD);

        // WHEN
        let (frames, samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "worker_loop"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, &["worker_loop"]);
        assert_has_source_files(&frames, &["worker_loop"]);
        assert_minimum_samples(&samples, 3);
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
            stderr.contains("not a python") || stderr.contains("requires a python"),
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
            stderr.contains("not a python") || stderr.contains("requires a python"),
            "Should explain that exception mode requires Python, got: {stderr}"
        );
    }

    #[test]
    fn test_mode_wall_allowed_for_native() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = profile_pid_with_mode(fixture.pid(), "3", Some("wall"));

        // THEN
        assert_symbols_resolved(&frames, &["inner_loop"]);
        assert_has_line_numbers(&frames, &["inner_loop"]);
        assert_has_source_files(&frames, &["inner_loop"]);
        assert_minimum_samples(&samples, 3);
    }

    #[test]
    fn test_mode_cpu_allowed_for_native() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = profile_pid_with_mode(fixture.pid(), "3", Some("cpu"));

        // THEN
        assert_symbols_resolved(&frames, &["inner_loop"]);
        assert_has_line_numbers(&frames, &["inner_loop"]);
        assert_has_source_files(&frames, &["inner_loop"]);
        assert_minimum_samples(&samples, 3);
    }
}

mod spawn_fallback {
    use super::*;

    #[test]
    fn test_spawn_native_binary_with_symbols() {
        // GIVEN
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let bin_path = compile_c_fixture(temp_dir.path(), "spawn_fixture", C_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = spawn_and_profile(&bin_path, true);

        // THEN
        let expected = &["main", "compute", "inner_loop"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_call_chain(&samples, &frames, expected);
        assert_minimum_samples(&samples, 3);
    }
}

mod native_only_flag {
    use super::*;

    #[test]
    fn test_native_only_flag_skips_python_check() {
        // GIVEN
        let fixture = NativeFixture::spawn_c(C_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = profile_pid(fixture.pid(), "3");

        // THEN
        let expected = &["main", "compute", "inner_loop"];
        assert_symbols_resolved(&frames, expected);
        assert_has_line_numbers(&frames, expected);
        assert_has_source_files(&frames, expected);
        assert_call_chain(&samples, &frames, expected);
        assert_minimum_samples(&samples, 3);
    }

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
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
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
    fn test_spawn_native_flag_on_non_python() {
        // GIVEN
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let bin_path = compile_c_fixture(temp_dir.path(), "spawn_native", C_SINGLE_THREAD);

        // WHEN
        let (frames, samples) = spawn_and_profile(&bin_path, false);

        // THEN
        assert_symbols_resolved(&frames, &["main", "compute", "inner_loop"]);
        assert_minimum_samples(&samples, 3);
    }
}

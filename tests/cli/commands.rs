//! CLI Integration Tests for chronon
//!
//! These tests verify the CLI commands (`run`, `dump`, `replay`) work correctly
//! with real Python processes. Uses socket-based synchronization.
//!
//! ## Running Tests
//!
//! ```bash
//! cargo build
//! CHRONON_TEST_PYTHON=/path/to/python3.13+ cargo test --test cli commands::
//! ```

use crate::common;
#[cfg(target_os = "linux")]
use crate::core_file;
use chronon_formats::collectors::binary_format::ProfileReader;
use chronon_formats::collectors::{BinaryCollector, Collector};
use chronon_unwind::ThreadStatus;
use chronon_unwind::{FrameInfo, FrameList, LocationInfo};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::{combined_output, read_json_file, run_chronon};

use tempfile::{NamedTempFile, TempDir};

use common::{
    accept_with_timeout, chronon_binary_path, create_server_socket_ephemeral,
    setup_python_with_socket, wait_for_signal, PythonFixture,
};
#[cfg(target_os = "linux")]
use core_file::generate_core_file;

const STRESS_RESILIENT_STARTUP_ARGS: &[&str] = &["--startup-timeout", "10s"];

fn preview(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(target_os = "linux")]
fn wait_for_linux_syscall(pid: i32, expected: &str) {
    wait_for_linux_syscalls(pid, &[expected]);
}

#[cfg(target_os = "linux")]
fn wait_for_linux_syscalls(pid: i32, expected: &[&str]) {
    let inspector = chronon_process::syscall::Inspector::new(pid)
        .expect("open test process for syscall inspection");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut consecutive_matches = 0;
    let mut last_observed = Vec::new();

    while std::time::Instant::now() < deadline {
        last_observed = std::fs::read_dir(format!("/proc/{pid}/task"))
            .expect("list test process threads")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_string_lossy().parse::<u64>().ok())
            .filter_map(|raw| chronon_process::NativeThreadId::try_from(raw).ok())
            .filter_map(|thread_id| inspector.inspect(thread_id).ok())
            .filter_map(|inspection| inspection.description)
            .collect();
        if expected.iter().all(|name| {
            last_observed
                .iter()
                .any(|observed| observed == name || observed.starts_with(&format!("{name}(")))
        }) {
            consecutive_matches += 1;
            if consecutive_matches == 2 {
                return;
            }
        } else {
            consecutive_matches = 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    panic!(
        "PID {pid} did not keep syscalls {expected:?} blocked together; last observed: {last_observed:?}"
    );
}

#[cfg(target_os = "linux")]
fn spawn_blocked_fifo_reader() -> (TempDir, PythonFixture, String) {
    let temp_dir = TempDir::new().expect("create syscall test directory");
    let fifo = temp_dir.path().join("blocked.fifo");
    nix::unistd::mkfifo(
        &fifo,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .expect("create syscall test FIFO");
    let fifo_display = fifo.to_string_lossy().into_owned();
    let script = format!(
        r#"
import os

fd = os.open({fifo:?}, os.O_RDWR)
os.read(fd, 1)
"#,
        fifo = fifo_display,
    );
    let fixture = PythonFixture::spawn_script(&script);
    wait_for_linux_syscall(fixture.pid(), "read");
    (temp_dir, fixture, fifo_display)
}

#[cfg(target_os = "linux")]
fn gecko_leaf_frames(profile: &serde_json::Value) -> Vec<(&str, Option<&str>)> {
    let strings = profile["shared"]["stringArray"]
        .as_array()
        .expect("Gecko shared string array");
    let mut names = Vec::new();

    for thread in profile["threads"].as_array().expect("Gecko threads array") {
        let stacks = &thread["stackTable"];
        let frames = stacks["frame"].as_array().expect("stack frame indices");
        let prefixes = stacks["prefix"].as_array().expect("stack prefix indices");
        let frame_funcs = thread["frameTable"]["func"]
            .as_array()
            .expect("frame function indices");
        let func_names = thread["funcTable"]["name"]
            .as_array()
            .expect("function name indices");

        for sample in thread["samples"]["stack"]
            .as_array()
            .expect("sample stack indices")
        {
            let Some(stack_index) = sample.as_u64().map(|value| value as usize) else {
                continue;
            };
            let frame_index = frames[stack_index].as_u64().expect("frame index") as usize;
            let func_index = frame_funcs[frame_index].as_u64().expect("function index") as usize;
            let name_index = func_names[func_index].as_u64().expect("name index") as usize;
            let name = strings[name_index].as_str().expect("function name");
            let parent = prefixes[stack_index].as_u64().map(|parent_index| {
                let parent_frame = frames[parent_index as usize]
                    .as_u64()
                    .expect("parent frame index") as usize;
                let parent_func = frame_funcs[parent_frame]
                    .as_u64()
                    .expect("parent function index") as usize;
                let parent_name = func_names[parent_func]
                    .as_u64()
                    .expect("parent function name index")
                    as usize;
                strings[parent_name].as_str().expect("parent function name")
            });
            names.push((name, parent));
        }
    }

    names
}

/// Run chronon profiling on a PID with the specified format and duration.
fn run_chronon_profile(pid: i32, format: &str, output_path: &str, duration_secs: u64) -> Output {
    run_chronon(&[
        "run",
        "-p",
        &pid.to_string(),
        "-f",
        format,
        "-o",
        output_path,
        "-d",
        &duration_secs.to_string(),
    ])
}

/// Assert that a chronon command succeeded, with helpful error output on failure.
fn assert_chronon_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{} failed with status {:?}\nstdout: {}\nstderr: {}",
        context,
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Assert that output contains any of the specified patterns (case-insensitive).
fn assert_output_contains_any(output: &Output, patterns: &[&str], context: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}").to_lowercase();

    assert!(
        patterns
            .iter()
            .any(|p| combined.contains(&p.to_lowercase())),
        "{}: expected one of {:?} in output.\nGot: {}",
        context,
        patterns,
        preview(&combined, 500)
    );
}

fn assert_stderr_contains(output: &Output, pattern: &str, context: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr_lower = stderr.to_lowercase();
    let pattern_lower = pattern.to_lowercase();

    assert!(
        stderr_lower.contains(&pattern_lower),
        "{context}: expected '{pattern}' in stderr.\nGot stderr: {}",
        preview(&stderr, 800)
    );
}

fn assert_stderr_not_contains(output: &Output, pattern: &str, context: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !stderr.contains(pattern),
        "{context}: did not expect '{pattern}' in stderr.\nGot stderr: {}",
        preview(&stderr, 800)
    );
}

fn assert_stderr_not_contains_any(output: &Output, patterns: &[&str], context: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    for pattern in patterns {
        assert!(
            !stderr.contains(pattern),
            "{context}: did not expect '{pattern}' in stderr.\nGot stderr: {}",
            preview(&stderr, 800)
        );
    }
}

fn assert_svg_output(path: &str) {
    let content = std::fs::read_to_string(path).expect("Failed to read output file");
    assert!(
        content.contains("<svg"),
        "Output should be SVG flamegraph, got: {}",
        preview(&content, 200)
    );
}

fn assert_svg_has_python_frames(path: &str) {
    let content = std::fs::read_to_string(path).expect("Failed to read output file");
    assert!(
        content.contains("&lt;module&gt;"),
        "Expected Python frames in SVG output. Preview: {}",
        preview(&content, 500)
    );
}

fn assert_file_contains(path: impl AsRef<std::path::Path>, expected: &str, context: &str) {
    let path = path.as_ref();
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("Failed to read '{}': {e}", path.display()));
    assert!(
        content.contains(expected),
        "{context}: expected '{expected}' in '{}'. Preview: {}",
        path.display(),
        preview(&content, 500)
    );
}

fn socket_ready_profiled_sleep_script(port: u16, sleep_secs: u64) -> String {
    format!(
        r"
import socket, time

def profiled_sleep(sock, sleep_secs):
    sock.sendall(b'ready\n')
    time.sleep(sleep_secs)

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
profiled_sleep(sock, {sleep_secs})
"
    )
}

const PROFILED_FUNC_NAME: &str = "profiled_sleep";
const MIN_EXPECTED_PROFILE_ELAPSED: std::time::Duration = std::time::Duration::from_millis(1500);

fn binary_sample_preview(reader: &ProfileReader, limit: usize) -> String {
    let mut cursor = reader.samples().expect("open sample stream");
    let mut preview = String::new();
    let mut preview_count = 0;

    while preview_count < limit {
        let Some(sample) = cursor.next_sample() else {
            break;
        };

        if !preview.is_empty() {
            preview.push_str(" | ");
        }

        match sample {
            Ok(sample) => {
                let _ = write!(
                    preview,
                    "tid={} ts={} [",
                    sample.thread_id.as_u64(),
                    sample.timestamp_us
                );

                let mut wrote_frame = false;
                for &idx in sample.frames.iter().take(6) {
                    let Ok(frame) = reader.resolve(idx) else {
                        continue;
                    };
                    if wrote_frame {
                        preview.push_str(" <- ");
                    }
                    let _ = write!(
                        preview,
                        "{}:{} {}",
                        frame.file_name, frame.line, frame.func_name
                    );
                    wrote_frame = true;
                }
                preview.push(']');
                preview_count += 1;
            }
            Err(err) => {
                let _ = write!(preview, "decode error: {err}");
                break;
            }
        }
    }

    preview
}

struct ProfileSummary {
    total_samples: u32,
    matching_samples: usize,
    preview: String,
}

struct ThreadSampleCounts {
    sample_interval_us: u64,
    counts_by_thread: HashMap<u64, usize>,
    total_samples: u32,
}

pub(super) fn binary_sample_has_function(
    reader: &ProfileReader,
    sample: &chronon_formats::collectors::binary_format::SampleRef<'_>,
    expected_func: &str,
) -> bool {
    sample
        .frames
        .iter()
        .any(|&idx| reader.resolve(idx).ok().map(|frame| frame.func_name) == Some(expected_func))
}

fn binary_profile_summary(
    path: impl AsRef<std::path::Path>,
    expected_func: &str,
) -> ProfileSummary {
    let path = path.as_ref();
    let reader = ProfileReader::open(path)
        .unwrap_or_else(|e| panic!("Failed to open binary profile '{}': {e}", path.display()));
    let total_samples = reader.sample_count();
    let mut cursor = reader.samples().expect("open sample stream");
    let mut matching_samples = 0;

    while let Some(sample) = cursor.next_sample() {
        let sample = sample.expect("Failed to decode binary sample");
        if binary_sample_has_function(&reader, &sample, expected_func) {
            matching_samples += 1;
        }
    }

    ProfileSummary {
        total_samples,
        matching_samples,
        preview: binary_sample_preview(&reader, 8),
    }
}

fn assert_binary_output_has_function(path: impl AsRef<std::path::Path>, expected_func: &str) {
    let path = path.as_ref();
    let summary = binary_profile_summary(path, expected_func);

    assert!(
        summary.total_samples > 0,
        "Binary profile should contain samples: {}",
        path.display()
    );

    if summary.matching_samples == 0 {
        panic!(
            "Expected at least one sample containing function '{expected_func}' in '{}', \
             got {}/{}. Samples: {}",
            path.display(),
            summary.matching_samples,
            summary.total_samples,
            summary.preview,
        );
    }
}

fn binary_sample_counts_by_thread_for_function(
    path: impl AsRef<std::path::Path>,
    expected_func: &str,
) -> ThreadSampleCounts {
    let path = path.as_ref();
    let reader = ProfileReader::open(path)
        .unwrap_or_else(|e| panic!("Failed to open binary profile '{}': {e}", path.display()));
    let sample_interval_us = reader
        .sample_interval()
        .map(std::num::NonZeroU64::get)
        .expect("binary profile should contain a sample interval");
    let total_samples = reader.sample_count();
    let mut counts = HashMap::new();
    let mut cursor = reader.samples().expect("open sample stream");

    while let Some(sample) = cursor.next_sample() {
        let sample = sample.expect("Failed to decode binary sample");
        if binary_sample_has_function(&reader, &sample, expected_func) {
            *counts.entry(sample.thread_id.as_u64()).or_insert(0) += 1;
        }
    }

    ThreadSampleCounts {
        sample_interval_us,
        counts_by_thread: counts,
        total_samples,
    }
}

fn assert_profile_elapsed(
    output: &std::process::Output,
    elapsed: std::time::Duration,
    context: &str,
) {
    assert!(
        elapsed >= MIN_EXPECTED_PROFILE_ELAPSED,
        "{context}: profiling should run close to the requested duration; elapsed={elapsed:?}\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_profile_output(
    output: &std::process::Output,
    elapsed: std::time::Duration,
    output_path: &str,
    extra_args: &[&str],
    context: &str,
) {
    assert_chronon_success(output, context);
    assert_profile_elapsed(output, elapsed, context);
    if extra_args.windows(2).any(|w| w == ["-f", "binary"]) {
        assert_binary_output_has_function(output_path, PROFILED_FUNC_NAME);
    } else {
        assert_svg_output(output_path);
        assert_svg_has_python_frames(output_path);
    }
}

/// Compile a minimal C program from source and return its path plus a guard
/// that keeps the temp dir alive.
fn build_native_program(source_name: &str, source: &str) -> (PathBuf, TempDir) {
    let temp_dir = common::native_fixture_build_dir();
    let src = temp_dir.path().join(source_name);
    let bin = temp_dir.path().join("chronon-test-program");
    std::fs::write(&src, source)
        .unwrap_or_else(|e| panic!("Failed to write {}: {e}", src.display()));

    let output = Command::new("cc")
        .args([
            "-g",
            "-O0",
            "-o",
            bin.to_str().unwrap(),
            src.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run cc");
    assert!(
        output.status.success(),
        "C compilation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    (bin, temp_dir)
}

fn build_forking_wrapper() -> (PathBuf, TempDir) {
    build_native_program(
        "forking_wrapper.c",
        r#"#include <sys/wait.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 3) return 2;
    if (fork() == 0) {
        char *args[] = {argv[1], argv[2], 0};
        execv(argv[1], args);
        _exit(127);
    }
    while (wait(0) > 0) {}
    return 0;
}
"#,
    )
}

/// Compile a minimal C program that sleeps forever.
/// Returns the child process and a guard that keeps the temp dir alive.
/// Uses a compiled-from-source binary to avoid macOS SIP restrictions on
/// system binaries like `/bin/sleep`.
fn spawn_native_sleeper() -> (std::process::Child, TempDir) {
    let (bin, temp_dir) =
        build_native_program("sleeper.c", "int main(void) { for(;;) {} return 0; }\n");
    let child = Command::new(&bin)
        .spawn()
        .unwrap_or_else(|e| panic!("Failed to spawn {}: {e}", bin.display()));
    (child, temp_dir)
}

mod run_output_formats {
    use super::*;

    #[test]
    fn test_run_flamegraph_output() {
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon_profile(fixture.pid(), "flamegraph", &output_path, 1);

        assert_chronon_success(&output, "Flamegraph profiling");
        assert_svg_output(&output_path);
        assert_svg_has_python_frames(&output_path);
    }

    #[test]
    fn test_run_binary_output() {
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon_profile(fixture.pid(), "binary", &output_path, 1);

        assert_chronon_success(&output, "Binary profiling");
        let bytes = std::fs::read(&output_path).expect("Failed to read binary output");
        assert!(
            bytes.len() >= 4 && (&bytes[0..4] == b"TACH" || &bytes[0..4] == b"HCAT"),
            "Binary should start with TACH/HCAT magic. Got: {:?}",
            &bytes[..bytes.len().min(20)]
        );
        assert!(
            bytes.len() > 100,
            "Binary output should contain actual profiling data, got only {} bytes",
            bytes.len()
        );
        let reader = ProfileReader::open(&output_path).expect("Failed to open binary output");
        assert_eq!(reader.stats().compression, "zstd");
    }

    #[test]
    fn test_run_binary_compression_can_be_disabled() {
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-f",
            "binary",
            "-o",
            &output_path,
            "-d",
            "1",
            "--binary-compression=false",
        ]);

        assert_chronon_success(&output, "Uncompressed binary profiling");
        let reader = ProfileReader::open(&output_path).expect("Failed to open binary output");
        assert_eq!(reader.stats().compression, "none");
    }

    #[test]
    fn test_run_rate_is_per_captured_thread() {
        const WORKER_COUNT: usize = 10;
        const RATE_HZ: &str = "10";
        const EXPECTED_INTERVAL_US: u64 = 100_000;
        const MIN_WORKER_THREADS_WITH_RATE: usize = 8;
        const MIN_SAMPLES_PER_WORKER: usize = 8;

        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r#"
import socket
import threading
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(("localhost", {port}))

ready = threading.Barrier({worker_count_plus_main})

def worker():
    ready.wait()
    time.sleep(10)

threads = [threading.Thread(target=worker) for _ in range({worker_count})]
for thread in threads:
    thread.start()

ready.wait()
sock.sendall(b"ready\n")

for thread in threads:
    thread.join()
"#,
            worker_count = WORKER_COUNT,
            worker_count_plus_main = WORKER_COUNT + 1,
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-f",
            "binary",
            "-o",
            &output_path,
            "-d",
            "2",
            "-r",
            RATE_HZ,
            "-q",
        ]);

        assert_chronon_success(&output, "Binary profiling with per-thread rate");

        let counts = binary_sample_counts_by_thread_for_function(&output_path, "worker");
        assert_eq!(
            counts.sample_interval_us, EXPECTED_INTERVAL_US,
            "`-r {RATE_HZ}` should store the per-thread interval"
        );

        let mut worker_counts = counts
            .counts_by_thread
            .values()
            .copied()
            .collect::<Vec<_>>();
        worker_counts.sort_unstable();
        let threads_with_expected_rate = worker_counts
            .iter()
            .filter(|&&count| count >= MIN_SAMPLES_PER_WORKER)
            .count();

        assert!(
            threads_with_expected_rate >= MIN_WORKER_THREADS_WITH_RATE,
            "`-r {RATE_HZ}` should sample each captured worker well above the rate that \
             would result from dividing it across threads. counts={worker_counts:?}, \
             total_samples={}",
            counts.total_samples
        );
    }

    #[test]
    fn test_run_gecko_output() {
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon_profile(fixture.pid(), "gecko", &output_path, 1);

        assert_chronon_success(&output, "Gecko profiling");
        let json = read_json_file(&output_path);
        assert!(json.get("meta").is_some(), "Gecko JSON should have 'meta'");
        let threads = json
            .get("threads")
            .and_then(|v| v.as_array())
            .expect("Gecko JSON should have 'threads' array");
        assert!(
            !threads.is_empty(),
            "Gecko JSON should have at least one thread"
        );
    }

    #[test]
    fn test_run_stackcollapse_output() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        // WHEN
        let output = run_chronon_profile(fixture.pid(), "stackcollapse", &output_path, 1);

        // THEN
        assert_chronon_success(&output, "Stackcollapse profiling");
        let content =
            std::fs::read_to_string(&output_path).expect("Failed to read stackcollapse output");
        assert!(!content.is_empty(), "Output should not be empty");
        // Verify collapsed stack format: each line is "frame1;frame2 count"
        for line in content.lines() {
            let last_space = line.rfind(' ').unwrap_or_else(|| {
                panic!("Each line should have 'stack count' format, got: {line}")
            });
            let count_str = &line[last_space + 1..];
            assert!(
                count_str.parse::<u64>().is_ok(),
                "Count should be numeric, got: {count_str}"
            );
        }
    }

    #[test]
    fn test_run_pprof_writes_gzip_output() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        // WHEN
        let output = run_chronon_profile(fixture.pid(), "pprof", &output_path, 1);

        // THEN
        assert_chronon_success(&output, "pprof profiling");
        let bytes = std::fs::read(&output_path).expect("read pprof output");
        assert!(
            bytes.starts_with(&[0x1f, 0x8b]),
            "pprof output should use the required gzip encoding"
        );
    }

    #[test]
    fn test_run_stackcollapse_with_opcodes_output() {
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r#"
import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(("localhost", {port}))

def target():
    sock.sendall(b"ready\n")
    time.sleep(10)

target()
"#
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-f",
            "stackcollapse",
            "--opcodes",
            "-o",
            &output_path,
            "-d",
            "1",
        ]);

        assert_chronon_success(&output, "Stackcollapse profiling with opcodes");
        let content =
            std::fs::read_to_string(&output_path).expect("Failed to read stackcollapse output");
        assert!(
            content.contains("target"),
            "Output should contain the Python frame name.\nContent preview: {}",
            preview(&content, 500)
        );
        assert!(
            content.contains("opcode:"),
            "Output should contain synthetic opcode frames.\nContent preview: {}",
            preview(&content, 500)
        );
    }

    #[test]
    fn test_run_stackcollapse_full_filenames_output() {
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-f",
            "stackcollapse",
            "--full-filenames",
            "-o",
            &output_path,
            "-d",
            "1",
        ]);

        assert_chronon_success(&output, "Stackcollapse profiling with full filenames");
        assert_file_contains(
            &output_path,
            &fixture.script_path.to_string_lossy(),
            "Stackcollapse full-filenames output",
        );
    }

    #[test]
    fn test_run_chrometrace_output() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        // WHEN
        let output = run_chronon_profile(fixture.pid(), "chrometrace", &output_path, 1);

        // THEN
        assert_chronon_success(&output, "Chrometrace profiling");
        common::chrometrace::assert_chrometrace_trace(&output_path);
    }

    #[test]
    fn test_run_speedscope_output() {
        let (fixture, _stream) = setup_python_with_socket(10);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon_profile(fixture.pid(), "speedscope", &output_path, 1);

        assert_chronon_success(&output, "Speedscope profiling");
        let json = read_json_file(&output_path);
        assert!(json.get("$schema").is_some(), "Should have '$schema'");
        let profiles = json
            .get("profiles")
            .and_then(|v| v.as_array())
            .expect("Should have 'profiles' array");
        assert!(!profiles.is_empty(), "Should have at least one profile");
        let frames = json
            .pointer("/shared/frames")
            .and_then(|v| v.as_array())
            .expect("Should have shared frames");
        assert!(
            !frames.is_empty(),
            "Should have at least one frame definition"
        );
    }
}

mod replay_command {
    use super::*;

    fn write_binary_spool(path: &Path, pid: i32, func_name: &str) {
        write_binary_spool_samples(path, pid, func_name, &[1_001_000]);
    }

    fn write_binary_spool_samples(path: &Path, pid: i32, func_name: &str, timestamps: &[u64]) {
        let mut collector = BinaryCollector::new(
            path,
            (3, 14, 0),
            1_000_000,
            std::num::NonZeroU64::new(1_000),
            false,
        )
        .expect("Failed to create binary collector");
        let frames = FrameList::owned(vec![FrameInfo {
            file_name: "merge_test.py".into(),
            location: LocationInfo {
                lineno: 7,
                end_lineno: 7,
                column: 0,
                end_column: 0,
            },
            func_name: func_name.into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }]);
        for &timestamp in timestamps {
            collector
                .collect(pid, 1, timestamp, &frames, ThreadStatus::ON_CPU)
                .expect("Failed to write sample");
        }
        Box::new(collector)
            .finish()
            .expect("Failed to finish binary spool");
    }

    #[test]
    fn replay_binary_compression_defaults_and_override() {
        let directory = TempDir::new().unwrap();
        let first = directory.path().join("first.bin");
        let second = directory.path().join("second.bin");
        let output = directory.path().join("output.bin");
        write_binary_spool(&first, 101, "first");
        write_binary_spool(&second, 102, "second");
        let first = first.to_string_lossy();
        let second = second.to_string_lossy();
        let output_path = output.to_string_lossy();
        for merge in [false, true] {
            for compression in [None, Some("true"), Some("false")] {
                let mut args = vec!["replay", &first, "-f", "binary", "-o", &output_path];
                if merge {
                    args.extend(["--merge", &second]);
                }
                if let Some(value) = compression {
                    args.extend(["--binary-compression", value]);
                }
                assert_chronon_success(&run_chronon(&args), "binary replay compression");
                let reader = ProfileReader::open(&output).unwrap();
                assert_eq!(
                    reader.stats().compression,
                    if compression == Some("false") {
                        "none"
                    } else {
                        "zstd"
                    }
                );
                let mut cursor = reader.samples().unwrap();
                let mut count = 0;
                while let Some(sample) = cursor.next_sample() {
                    sample.unwrap();
                    count += 1;
                }
                assert_eq!(count, if merge { 2 } else { 1 });
            }
        }
        let invalid = run_chronon(&[
            "replay",
            &first,
            "-f",
            "speedscope",
            "--binary-compression",
            "false",
        ]);
        assert!(!invalid.status.success());
        assert!(combined_output(&invalid).contains("requires `--format binary`"));
    }

    #[test]
    fn test_replay_to_chrometrace_output() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(10);

        let temp_binary = NamedTempFile::new().expect("Failed to create temp binary file");
        let binary_path = temp_binary.path().to_string_lossy().to_string();
        let profile_output = run_chronon_profile(fixture.pid(), "binary", &binary_path, 1);
        assert_chronon_success(&profile_output, "Binary profiling for replay");

        let temp_trace = NamedTempFile::new().expect("Failed to create temp trace file");
        let trace_path = temp_trace.path().to_string_lossy().to_string();

        // WHEN
        let replay_output = run_chronon(&[
            "replay",
            &binary_path,
            "-f",
            "chrometrace",
            "-o",
            &trace_path,
        ]);

        // THEN
        assert_chronon_success(&replay_output, "Replay to Chrometrace");

        common::chrometrace::assert_chrometrace_trace(&trace_path);
    }

    #[test]
    fn test_replay_stackcollapse_with_opcodes_output() {
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r#"
import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(("localhost", {port}))

def target():
    sock.sendall(b"ready\n")
    time.sleep(10)

target()
"#
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        let temp_binary = NamedTempFile::new().expect("Failed to create temp binary file");
        let binary_path = temp_binary.path().to_string_lossy().to_string();
        let profile_output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-f",
            "binary",
            "--opcodes",
            "-o",
            &binary_path,
            "-d",
            "1",
        ]);
        assert_chronon_success(&profile_output, "Binary profiling with opcodes for replay");

        let temp_folded = NamedTempFile::new().expect("Failed to create temp folded file");
        let folded_path = temp_folded.path().to_string_lossy().to_string();

        let replay_output = run_chronon(&[
            "replay",
            &binary_path,
            "-f",
            "stackcollapse",
            "--opcodes",
            "-o",
            &folded_path,
        ]);

        assert_chronon_success(&replay_output, "Replay to stackcollapse with opcodes");

        let content =
            std::fs::read_to_string(&folded_path).expect("Failed to read replayed output");
        assert!(
            content.contains("target"),
            "Replay output should contain the Python frame name.\nContent preview: {}",
            preview(&content, 500)
        );
        assert!(
            content.contains("opcode:"),
            "Replay output should contain synthetic opcode frames.\nContent preview: {}",
            preview(&content, 500)
        );
    }

    #[test]
    fn test_replay_merge_status_goes_to_stderr_not_stdout() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let bundle_dir = temp_dir.path().join("merged.gecko.json.chronon.d");
        std::fs::create_dir_all(&bundle_dir).expect("Failed to create bundle dir");
        write_binary_spool(&bundle_dir.join("process.101.bin"), 101, "merged_child");

        let output_path = temp_dir.path().join("merged.gecko.json");
        let replay_output = run_chronon(&[
            "replay",
            &bundle_dir.to_string_lossy(),
            "--merge",
            "-f",
            "gecko",
            "-o",
            &output_path.to_string_lossy(),
        ]);

        assert_chronon_success(&replay_output, "Merged replay");
        let stdout = String::from_utf8_lossy(&replay_output.stdout);
        let stderr = String::from_utf8_lossy(&replay_output.stderr);
        assert!(
            !stdout.contains("Replaying") && !stdout.contains("Wrote profile to"),
            "merged replay status should not be written to stdout.\nstdout: {stdout}\nstderr: {stderr}"
        );
        assert!(
            stderr.contains("Replaying") && stderr.contains("Wrote profile to"),
            "merged replay status should be written to stderr.\nstderr: {stderr}"
        );
        assert!(read_json_file(&output_path.to_string_lossy())["threads"].is_array());
    }

    #[test]
    fn test_replay_merge_downsample_cli_applies_stride() {
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let parent_path = temp_dir.path().join("parent.bin");
        let child_path = temp_dir.path().join("child.bin");
        write_binary_spool_samples(
            &parent_path,
            101,
            "parent",
            &[1_001_000, 1_001_500, 1_002_000, 1_002_500],
        );
        write_binary_spool_samples(
            &child_path,
            202,
            "child",
            &[1_001_100, 1_001_600, 1_002_100],
        );

        let output_path = temp_dir.path().join("downsampled.gecko.json");
        let replay_output = run_chronon(&[
            "replay",
            &parent_path.to_string_lossy(),
            &child_path.to_string_lossy(),
            "--merge",
            "--merge-downsample",
            "2",
            "-f",
            "gecko",
            "-o",
            &output_path.to_string_lossy(),
        ]);

        assert_chronon_success(&replay_output, "Merged replay with downsampling");
        let json = read_json_file(&output_path.to_string_lossy());
        let total_samples: u64 = json["threads"]
            .as_array()
            .expect("Gecko output should contain threads")
            .iter()
            .map(|thread| {
                thread["samples"]["length"]
                    .as_u64()
                    .expect("thread should have a sample length")
            })
            .sum();

        assert_eq!(
            total_samples, 4,
            "stride 2 should keep two parent samples and two child samples"
        );
        assert_eq!(
            json["meta"]["interval"].as_f64(),
            Some(2.0),
            "stride 2 should double Gecko's represented sample interval"
        );
    }
}

mod run_error_cases {
    use super::*;

    const PYTHON_EXIT_7_AFTER_DELAY: &str = "import time, sys; time.sleep(0.15); sys.exit(7)";
    const PYTHON_EXIT_42_AFTER_DELAY: &str = "import time, sys; time.sleep(0.15); sys.exit(42)";

    #[test]
    fn test_run_invalid_pid() {
        let output = run_chronon(&["run", "-p", "999999999", "-d", "1"]);
        assert!(!output.status.success(), "Should fail for invalid PID");
        assert_output_contains_any(
            &output,
            &[
                "does not exist",
                "could not find a live process",
                "still running",
            ],
            "Invalid PID should be reported as a missing process",
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn test_run_non_python_pid_with_native_requires_python_process() {
        let (child, _temp_dir) = spawn_native_sleeper();
        let pid = child.id();
        let _guard = scopeguard::guard(child, |mut c| {
            let _ = c.kill();
            let _ = c.wait();
        });

        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "--native",
            "-p",
            &pid.to_string(),
            "-d",
            "1",
            "-o",
            &output_path,
        ]);

        assert!(
            !output.status.success(),
            "Hybrid native attach should fail for a non-Python process"
        );
        assert_output_contains_any(
            &output,
            &["--native-only", "python process", "native-only"],
            "Should explain that --native-only is required for a native process",
        );
    }

    #[test]
    fn test_run_non_python_pid_without_native_fails() {
        let (child, _temp_dir) = spawn_native_sleeper();
        let pid = child.id();
        let _guard = scopeguard::guard(child, |mut c| {
            let _ = c.kill();
            let _ = c.wait();
        });

        let output = run_chronon(&["run", "-p", &pid.to_string(), "-d", "1"]);

        assert!(!output.status.success(), "Should fail without --native");
        assert_output_contains_any(
            &output,
            &["not a python process", "--native", "--native-only"],
            "Should suggest --native or --native-only",
        );
    }

    #[test]
    fn test_run_native_blocking_warning() {
        let (fixture, _stream) = setup_python_with_socket(10);
        let tmp = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = tmp.path().to_str().unwrap();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "--native",
            "--blocking",
            "-r",
            "0",
            "-o",
            output_path,
            "-d",
            "1",
        ]);

        assert_chronon_success(&output, "Native+blocking profiling");
        assert_output_contains_any(
            &output,
            &["warning", "slowdown"],
            "Should warn about native+blocking",
        );
    }

    #[test]
    fn test_run_no_pid_no_command() {
        let output = run_chronon(&["run", "-d", "1"]);
        assert!(
            !output.status.success(),
            "Should fail without PID or command"
        );
        assert_output_contains_any(
            &output,
            &["pid", "command", "required", "usage", "error"],
            "Missing PID/command error",
        );
    }

    #[test]
    fn test_native_and_native_only_conflict() {
        // WHEN
        let output = run_chronon(&["run", "--native", "--native-only", "-p", "1", "-d", "1"]);

        // THEN
        assert!(
            !output.status.success(),
            "Should fail when both --native and --native-only are specified"
        );
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(
            stderr.contains("cannot be used with"),
            "Clap should report a conflict error, got: {stderr}"
        );
    }

    #[test]
    fn test_gecko_and_non_wall_mode_incompatible() {
        let python = common::python_path();
        let output = run_chronon(&[
            "run",
            "--format",
            "gecko",
            "--mode",
            "cpu",
            "--",
            &python,
            "-c",
            "print('x')",
        ]);

        assert!(
            !output.status.success(),
            "Should fail when --format gecko is used with non-wall --mode"
        );
        assert_output_contains_any(
            &output,
            &["incompatible", "--format gecko", "--mode"],
            "Gecko mode incompatibility error",
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_syscalls_and_cpu_mode_incompatible() {
        // GIVEN
        let args = ["run", "--pid", "1", "--syscalls", "--mode", "cpu"];

        // WHEN
        let output = run_chronon(&args);

        // THEN
        assert!(!output.status.success());
        assert_output_contains_any(
            &output,
            &["--syscalls", "--mode cpu", "incompatible"],
            "Syscall CPU mode incompatibility error",
        );
    }

    #[test]
    fn test_run_spawn_propagates_child_exit_code() {
        let python = common::python_path();
        assert_run_spawn_exit_code(
            &[],
            &[&python, "-c", PYTHON_EXIT_42_AFTER_DELAY],
            42,
            "chronon run should propagate the child exit code",
        );
    }

    #[test]
    fn test_run_spawn_blocking_propagates_child_exit_code() {
        let python = common::python_path();
        assert_run_spawn_exit_code(
            &["--blocking"],
            &[&python, "-c", PYTHON_EXIT_7_AFTER_DELAY],
            7,
            "chronon run --blocking should propagate the child exit code",
        );
    }

    #[test]
    fn test_run_spawn_native_propagates_child_exit_code() {
        let python = common::python_path();
        assert_run_spawn_exit_code(
            &["--native"],
            &[&python, "-c", PYTHON_EXIT_7_AFTER_DELAY],
            7,
            "chronon run --native should propagate the child exit code",
        );
    }

    #[test]
    fn test_run_spawn_blocking_native_propagates_child_exit_code() {
        let python = common::python_path();
        assert_run_spawn_exit_code(
            &["--blocking", "--native"],
            &[&python, "-c", PYTHON_EXIT_7_AFTER_DELAY],
            7,
            "chronon run --blocking --native should propagate the child exit code",
        );
    }

    #[test]
    fn test_run_spawn_native_only_propagates_child_exit_code() {
        let (program, _temp_dir) = build_native_program(
            "exit_7.c",
            "#include <unistd.h>\nint main(void) { usleep(150000); return 7; }\n",
        );
        assert_run_spawn_exit_code(
            &["--native-only"],
            &[program.to_str().unwrap()],
            7,
            "chronon run --native-only should propagate the child exit code",
        );
    }

    fn assert_run_spawn_exit_code(
        extra_run_args: &[&str],
        command: &[&str],
        expected: i32,
        context: &str,
    ) {
        let mut args = vec!["run"];
        if !extra_run_args.contains(&"--startup-timeout") {
            args.extend_from_slice(STRESS_RESILIENT_STARTUP_ARGS);
        }
        args.extend_from_slice(extra_run_args);
        args.push("--");
        args.extend_from_slice(command);

        let output = run_chronon(&args);
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{context}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

mod dump_command {
    use super::*;

    #[cfg(target_os = "linux")]
    fn first_dump_thread_id(output: &str) -> Option<u64> {
        output.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            let _icon = words.next()?;
            if words.next()? != "Thread" {
                return None;
            }
            words.next()?.parse().ok()
        })
    }

    #[cfg(target_os = "linux")]
    fn assert_dump_header_reports_test_script_cmdline(output: &Output, context: &str) {
        let combined = combined_output(output);
        let preview: String = combined.chars().take(2000).collect();
        assert!(
            combined.contains("Command line:"),
            "{context} should include the command line.\nGot: {preview}"
        );
        assert!(
            combined.contains("test_script.py"),
            "{context} command line should name the spawned script.\nGot: {preview}"
        );
    }

    #[test]
    fn test_dump_basic_stack_trace() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def deep_function():
    sock.sendall(b'ready\n')
    time.sleep(30)

def middle_function():
    deep_function()

def outer_function():
    middle_function()

outer_function()
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        // WHEN
        let output = run_chronon(&["dump", "-p", &fixture.pid().to_string()]);

        // THEN
        assert_chronon_success(&output, "Dump command");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for func in &["deep_function", "middle_function", "outer_function"] {
            assert!(
                combined.contains(func),
                "Dump output should contain '{func}' in the call stack.\nGot: {}",
                preview(&combined, 1000)
            );
        }
    }

    #[test]
    fn test_dump_json_reports_frames_and_locals() {
        let script = r#"
import os, socket, time
from pathlib import Path

os.chdir(Path(__file__).parent)
sock = socket.create_connection(('localhost', {port}))
source = """def inner(answer):
    values = ['a', 'b', [[[]]]]
    obj = type('', (), {})()
    obj.answer = answer
    sock.sendall(b'ready')
    time.sleep(30)  # tilde source line
"""
Path('~').write_text(source)
exec(compile(source, '~', 'exec'))

def outer():
    opaque = type('', (), {'__slots__': ()})()
    inner(42)

outer()
"#;
        let (fixture, _stream) = common::spawn_ready_python_fixture(script, b"ready").unwrap();
        let pid = fixture.pid().to_string();
        for opcodes in [false, true] {
            let mut args = vec!["dump", &pid, "--json", "--locals"];
            if opcodes {
                args.push("--opcodes");
            }
            let output = run_chronon(&args);
            assert_chronon_success(&output, "JSON dump");
            let dump: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(dump["version"], 1);
            assert_eq!(dump["pid"], fixture.pid());
            let frames = dump["interpreters"][0]["threads"][0]["frames"]
                .as_array()
                .unwrap();
            let pair = frames
                .windows(2)
                .find(|pair| pair[0]["function"] == "inner")
                .unwrap();
            let inner = &pair[0];
            assert_eq!(inner["file"], "~");
            assert!(inner["line"].as_i64().unwrap() > 0);
            assert_eq!(inner.get("opcode").is_some(), opcodes);
            assert_eq!(inner.get("opcode_name").is_some(), opcodes);
            if opcodes {
                assert!(inner["opcode"].is_u64() && inner["opcode_name"].is_string());
            }
            let vars = &inner["locals"]["variables"];
            assert_eq!(
                vars[0],
                serde_json::json!({"name":"answer","argument":true,"value":{"kind":"int","value":42}})
            );
            let items = &vars[1]["value"]["items"];
            assert_eq!(items[0], serde_json::json!({"kind":"str","value":"a"}));
            assert_eq!(
                items[2]["items"][0]["items"][0]["unverified"],
                "depth_limit"
            );
            assert_eq!(vars[2]["value"]["type"], "");
            assert_eq!(vars[2]["value"]["items"][0]["value"], vars[0]["value"]);
            let outer = &pair[1];
            assert_eq!(outer["function"], "outer");
            let opaque = &outer["locals"]["variables"][0];
            assert_eq!(opaque["name"], "opaque");
            assert_eq!(opaque["value"]["type"], "");
            assert!(opaque["value"]["address"]
                .as_str()
                .unwrap()
                .starts_with("0x"));
        }

        // Linux resolves relative source paths against the target's working directory.
        #[cfg(target_os = "linux")]
        {
            let output = run_chronon(&["dump", &pid]);
            assert_chronon_success(&output, "text dump of a source file named ~");
            assert!(String::from_utf8_lossy(&output.stdout).contains("tilde source line"));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_dump_header_reports_live_cmdline() {
        let (fixture, _stream) = setup_python_with_socket(30);

        let output = run_chronon(&["dump", "-p", &fixture.pid().to_string()]);

        assert_chronon_success(&output, "Dump command");
        assert_dump_header_reports_test_script_cmdline(&output, "Dump header");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_dump_syscalls_resolves_blocked_fifo() {
        // GIVEN
        let (_temp_dir, fixture, fifo_display) = spawn_blocked_fifo_reader();

        // WHEN
        let output = run_chronon(&[
            "dump",
            "--pid",
            &fixture.pid().to_string(),
            "--syscalls",
            "--no-source",
        ]);

        // THEN
        assert_chronon_success(&output, "Dump with --syscalls");
        let combined = combined_output(&output);
        let syscall_line = combined
            .lines()
            .find(|line| line.contains("Syscall:"))
            .unwrap_or_else(|| panic!("Dump should include a syscall line.\nGot: {combined}"));
        assert!(
            syscall_line.contains("Syscall: read("),
            "Dump should decode the blocked read.\nGot: {syscall_line}"
        );
        assert!(
            syscall_line.ends_with(&format!("{fifo_display})")),
            "Dump should show the resolved FIFO path without descriptor noise.\nGot: {syscall_line}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_dump_syscalls_preserves_non_utf8_fd_target() {
        // GIVEN
        let temp_dir = TempDir::new().expect("create syscall test directory");
        let mut fifo_bytes = temp_dir.path().as_os_str().as_bytes().to_vec();
        fifo_bytes.extend_from_slice(b"/bad-\xff\n-fifo");
        let fifo = PathBuf::from(std::ffi::OsString::from_vec(fifo_bytes));
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .expect("create non-UTF-8 FIFO");
        let python_path =
            fifo.as_os_str()
                .as_bytes()
                .iter()
                .fold(String::new(), |mut path, byte| {
                    write!(path, "\\x{byte:02x}").expect("write byte literal");
                    path
                });
        let fixture = PythonFixture::spawn_script(&format!(
            "import os\nfd = os.open(b\"{python_path}\", os.O_RDWR)\nos.read(fd, 1)\n"
        ));
        wait_for_linux_syscall(fixture.pid(), "read");

        // WHEN
        let output = run_chronon(&[
            "dump",
            "--pid",
            &fixture.pid().to_string(),
            "--syscalls",
            "--no-source",
        ]);

        // THEN
        assert_chronon_success(&output, "Dump with non-UTF-8 syscall fd target");
        let combined = combined_output(&output);
        let expected = format!("{}/bad-\\xff\\n-fifo)", temp_dir.path().to_string_lossy());
        assert!(
            combined.contains(&expected),
            "Dump should preserve and escape the raw fd target bytes.\nExpected: {expected}\nGot: {combined}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_dump_syscalls_uses_thread_private_fd_table_and_cwd() {
        // GIVEN
        let temp_dir = TempDir::new().expect("create task-scoped syscall test directory");
        let private_cwd = temp_dir.path().join("worker-cwd");
        std::fs::create_dir(&private_cwd).expect("create worker cwd");
        let fd_fifo = temp_dir.path().join("worker-fd.fifo");
        let cwd_fifo = private_cwd.join("blocked");
        let fifo_mode = nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR;
        nix::unistd::mkfifo(&fd_fifo, fifo_mode).expect("create fd-table FIFO");
        nix::unistd::mkfifo(&cwd_fifo, fifo_mode).expect("create cwd FIFO");
        let script = format!(
            r#"
import ctypes
import os
import threading
import time

libc = ctypes.CDLL(None, use_errno=True)

def unshare(flag):
    if libc.unshare(flag) != 0:
        raise OSError(ctypes.get_errno(), "unshare")

def private_files():
    unshare({clone_files})
    fd = os.open({fd_fifo:?}, os.O_RDWR)
    os.read(fd, 1)

def private_cwd():
    unshare({clone_fs})
    os.chdir({private_cwd:?})
    os.open("blocked", os.O_RDONLY)

threading.Thread(target=private_files).start()
threading.Thread(target=private_cwd).start()
while True:
    time.sleep(1)
"#,
            fd_fifo = fd_fifo.to_string_lossy(),
            private_cwd = private_cwd.to_string_lossy(),
            clone_files = nix::libc::CLONE_FILES,
            clone_fs = nix::libc::CLONE_FS,
        );
        let fixture = PythonFixture::spawn_script(&script);
        wait_for_linux_syscalls(fixture.pid(), &["read", "openat"]);

        // WHEN
        let output = run_chronon(&[
            "dump",
            "--pid",
            &fixture.pid().to_string(),
            "--syscalls",
            "--no-source",
        ]);

        // THEN
        assert_chronon_success(&output, "Dump with task-private fd table and cwd");
        let combined = combined_output(&output);
        assert!(
            combined.contains(&format!("read({})", fd_fifo.to_string_lossy())),
            "Dump should resolve the worker's private fd table.\nGot: {combined}"
        );
        assert!(
            combined.contains(&format!(
                "openat(cwd={}, path=\"blocked\")",
                private_cwd.to_string_lossy()
            )),
            "Dump should resolve the worker's private cwd.\nGot: {combined}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_run_syscalls_adds_gecko_leaf_frame_for_blocked_fifo() {
        // GIVEN
        let (_temp_dir, fixture, fifo_display) = spawn_blocked_fifo_reader();
        let output = NamedTempFile::new().expect("create Gecko profile output");
        let output_path = output.path().to_string_lossy().into_owned();

        // WHEN
        let result = run_chronon(&[
            "run",
            "--pid",
            &fixture.pid().to_string(),
            "--syscalls",
            "--format",
            "gecko",
            "--output",
            &output_path,
            "--duration",
            "500ms",
            "--rate",
            "50",
        ]);

        // THEN
        assert_chronon_success(&result, "Gecko profiling with --syscalls");
        let profile = read_json_file(&output_path);
        let leaves = gecko_leaf_frames(&profile);
        assert!(
            leaves.iter().any(|(leaf, parent)| {
                leaf.starts_with("syscall: read(")
                    && leaf.ends_with(&format!("{fifo_display})"))
                    && parent.is_some_and(|parent| !parent.starts_with("syscall: "))
            }),
            "expected the blocked FIFO read as the last Gecko call-tree frame; leaves={leaves:?}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_run_syscalls_ignores_threads_that_exit_during_snapshot_open() {
        // GIVEN
        let python = common::python_path();
        let output = NamedTempFile::new().expect("create thread-churn profile output");
        let output_path = output.path().to_string_lossy().into_owned();
        let script = r#"
import threading
import time

while True:
    thread = threading.Thread(target=time.sleep, args=(0.0003,))
    thread.start()
    thread.join()
"#;

        // WHEN
        let result = run_chronon(&[
            "run",
            "--syscalls",
            "--native-only",
            "--format",
            "stackcollapse",
            "--output",
            &output_path,
            "--duration",
            "500ms",
            "--",
            &python,
            "-c",
            script,
        ]);

        // THEN
        assert_chronon_success(&result, "Syscall profiling during thread churn");
        let stderr = String::from_utf8_lossy(&result.stderr);
        for warning in [
            "Syscall details are unavailable",
            "could not inspect blocked syscalls",
            "could not read syscall state",
            "could not decode the syscall snapshot",
            "internal procfs error while reading syscall state",
        ] {
            assert!(
                !stderr.contains(warning),
                "A disappearing thread should not produce `{warning}`.\nGot: {stderr}"
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_syscall_leaf_frame_survives_binary_replay() {
        // GIVEN
        let (_temp_dir, fixture, fifo_display) = spawn_blocked_fifo_reader();
        let outputs = TempDir::new().expect("create binary replay outputs");
        let binary = outputs.path().join("syscalls.bin");
        let collapsed = outputs.path().join("syscalls.folded");

        // WHEN
        let profile = run_chronon(&[
            "run",
            "--pid",
            &fixture.pid().to_string(),
            "--syscalls",
            "--format",
            "binary",
            "--output",
            binary.to_str().expect("UTF-8 binary path"),
            "--duration",
            "500ms",
            "--rate",
            "50",
        ]);

        // THEN
        assert_chronon_success(&profile, "binary profiling with --syscalls");

        // WHEN
        let replay = run_chronon(&[
            "replay",
            binary.to_str().expect("UTF-8 binary path"),
            "--format",
            "stackcollapse",
            "--output",
            collapsed.to_str().expect("UTF-8 collapsed path"),
        ]);

        // THEN
        assert_chronon_success(&replay, "replay of syscall-extended binary profile");

        let content = std::fs::read_to_string(collapsed).expect("read replayed stacks");
        assert!(
            content.lines().any(|line| {
                let stack = line.rsplit_once(' ').map_or(line, |(stack, _)| stack);
                stack.contains(";syscall: read(") && stack.ends_with(&format!("{fifo_display})"))
            }),
            "expected replayed stacks to end at the syscall leaf; output={content}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_dump_core_header_reports_core_cmdline() {
        let (fixture, _stream) = setup_python_with_socket(30);

        let Some((_core_dir, core_path)) = generate_core_file(fixture.pid()) else {
            eprintln!("Skipping test_dump_core_header_reports_core_cmdline: gcore not available");
            return;
        };

        let output = run_chronon(&["dump", "--core", core_path.to_str().unwrap()]);

        assert_chronon_success(&output, "Dump core command");
        assert_dump_header_reports_test_script_cmdline(&output, "Core dump header");

        let output = run_chronon(&[
            "dump",
            "--core",
            core_path.to_str().unwrap(),
            "--native-only",
            "--json",
        ]);
        assert_chronon_success(&output, "native-only JSON core dump");
        let dump: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(dump.get("pid"), Some(&serde_json::Value::Null));
        let threads = dump["interpreters"][0]["threads"].as_array().unwrap();
        let mut frames = threads.iter().flat_map(|t| t["frames"].as_array().unwrap());
        assert!(frames.clone().any(|f| f["kind"] == "native"));
        assert!(frames.all(|f| f["kind"] == "native" || f["file"].is_null()));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_dump_missing_core_reports_open_error() {
        let directory = TempDir::new().expect("tempdir");
        let core_path = directory.path().join("missing.core");
        let output = run_chronon(&["dump", "--core", core_path.to_str().unwrap()]);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success());
        assert!(output.stdout.is_empty(), "unexpected stdout: {output:?}");
        assert!(
            stderr.contains(core_path.to_str().unwrap()),
            "diagnostic did not identify the core path: {stderr}"
        );
    }

    #[test]
    fn test_dump_subprocesses_dumps_child_processes() {
        // GIVEN a Python parent that spawns a Python child; both connect to the
        // listener and signal readiness before sleeping in distinctly-named
        // functions, so the whole tree is live and Python-detectable by the
        // time we dump.
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r#"
import socket, time, subprocess, sys, os

child_code = """
import socket, time, os
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.connect(("localhost", {port}))
def child_worker():
    s.sendall(("child_ready %d\\n" % os.getpid()).encode())
    time.sleep(60)
child_worker()
"""

child = subprocess.Popen([sys.executable, "-c", child_code])

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(("localhost", {port}))

def parent_worker():
    sock.sendall(("parent_ready %d\n" % os.getpid()).encode())
    time.sleep(60)

parent_worker()
"#
        );
        let fixture = PythonFixture::spawn_script(&script);

        // Read one line from each of the two connections (order is not
        // guaranteed), then classify them by their marker.
        let mut conn_a = accept_with_timeout(&listener).expect("first subprocess connection");
        let line_a = wait_for_signal(&mut conn_a, b"\n").expect("first ready line");
        let mut conn_b = accept_with_timeout(&listener).expect("second subprocess connection");
        let line_b = wait_for_signal(&mut conn_b, b"\n").expect("second ready line");
        let ready = format!(
            "{}{}",
            String::from_utf8_lossy(&line_a),
            String::from_utf8_lossy(&line_b)
        );
        assert!(
            ready.contains("parent_ready") && ready.contains("child_ready"),
            "Both processes should report readiness. Got: {ready:?}"
        );
        let child_pid: i32 = ready
            .split_whitespace()
            .skip_while(|token| *token != "child_ready")
            .nth(1)
            .and_then(|token| token.parse().ok())
            .expect("child pid in child_ready message");

        // The child is spawned by the fixture's process, so the fixture's Drop
        // (which only kills the parent) would leak it. Reap it explicitly.
        struct KillOnDrop(i32);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                // SAFETY: this PID came from the live child started by the fixture.
                unsafe { libc::kill(self.0, libc::SIGKILL) };
            }
        }
        let _child_guard = KillOnDrop(child_pid);

        // WHEN
        let output = run_chronon(&["dump", "-p", &fixture.pid().to_string(), "--subprocesses"]);

        // THEN both the parent and the child stacks appear in one dump.
        assert_chronon_success(&output, "Dump with --subprocesses");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // Truncate by chars, not bytes: the dump output contains multibyte
        // symbols (●/◎/⚠), so a fixed byte offset can split a char and panic.
        let preview: String = combined.chars().take(2000).collect();
        assert!(
            combined.contains("parent_worker"),
            "Subprocess dump should contain the parent frame.\nGot: {preview}"
        );
        assert!(
            combined.contains("child_worker"),
            "Subprocess dump should contain the child frame.\nGot: {preview}"
        );
        assert!(
            combined.contains(&format!("PID {}", fixture.pid())),
            "Subprocess dump should have a header for the parent PID.\nGot: {preview}"
        );
        assert!(
            combined.contains(&format!("PID {child_pid} (child 1/1 of {})", fixture.pid())),
            "Subprocess dump should show the child's lineage.\nGot: {preview}"
        );

        let pid = fixture.pid().to_string();
        let output = run_chronon(&["dump", &pid, "--subprocesses", "--json"]);
        assert_chronon_success(&output, "subprocess JSON dump");
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let mut records = stdout
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
        for (pid, name) in [
            (fixture.pid(), "parent_worker"),
            (child_pid, "child_worker"),
        ] {
            let record = records.next().unwrap();
            assert_eq!(record["pid"], pid);
            let frames = record["interpreters"][0]["threads"][0]["frames"]
                .as_array()
                .unwrap();
            assert!(frames.iter().any(|frame| frame["function"] == name));
        }
        assert!(records.next().is_none());
    }

    #[test]
    fn test_dump_subprocesses_non_python_primary_is_not_fatal() {
        // GIVEN a non-Python primary process (a tight C loop with no Python
        // descendants). Without `--subprocesses` this would fatal with a
        // "not Python" diagnostic; with `--subprocesses` the primary is just
        // the tree root, so Chronon should warn and continue.
        let (child, _temp_dir) = spawn_native_sleeper();
        let native_pid = child.id() as i32;
        let _guard = scopeguard::guard(child, |mut c| {
            let _ = c.kill();
            let _ = c.wait();
        });

        // WHEN
        let output = run_chronon(&["dump", "-p", &native_pid.to_string(), "--subprocesses"]);

        // THEN the run succeeds, the user sees a warning naming the program
        // (the sleeper's /proc/<pid>/exe is readable, so non_python_summary
        // takes the rich-form branch), and the sweep reports no descendants
        // (since the sleeper doesn't spawn any). The key property is that exit
        // status is 0: historically this exact invocation aborted before
        // reaching the descendant sweep.
        assert_chronon_success(
            &output,
            "Dump --subprocesses with non-Python primary should not fatal",
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains(&format!("Process {native_pid} is running")),
            "Output should warn that the primary is not a Python process and name the program.\nGot: {combined}"
        );
        assert!(
            combined.contains(", not Python."),
            "Warning should end with the canonical 'not Python.' phrasing from non_python_summary.\nGot: {combined}"
        );
        assert!(
            combined.contains(&format!("No subprocesses found under PID {native_pid}")),
            "Output should report the empty descendant sweep.\nGot: {combined}"
        );
    }

    #[test]
    fn test_dump_no_source_flag() {
        // GIVEN
        let (fixture, _stream) = setup_python_with_socket(30);

        // WHEN
        let with_source = run_chronon(&["dump", "-p", &fixture.pid().to_string()]);
        let without_source =
            run_chronon(&["dump", "-p", &fixture.pid().to_string(), "--no-source"]);

        // THEN
        assert_chronon_success(&with_source, "Dump with source");
        assert_chronon_success(&without_source, "Dump with --no-source");

        let out_with = format!(
            "{}{}",
            String::from_utf8_lossy(&with_source.stdout),
            String::from_utf8_lossy(&with_source.stderr)
        );
        let out_without = format!(
            "{}{}",
            String::from_utf8_lossy(&without_source.stdout),
            String::from_utf8_lossy(&without_source.stderr)
        );

        assert!(
            !out_with.is_empty(),
            "Dump with-source output should not be empty"
        );

        // Source lines render as `> N | code`; the " | " separator is unique
        // to that layout (diagnostics use box-drawing, not ASCII pipe).
        let source_marker = " | ";
        assert!(
            out_with.contains(source_marker),
            "with-source output should contain a source line marker {source_marker:?}.\nGot:\n{out_with}"
        );
        assert!(
            !out_without.contains(source_marker),
            "--no-source output should not contain a source line marker {source_marker:?}.\nGot:\n{out_without}"
        );
    }

    #[test]
    fn test_dump_locals_flag() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time

module_marker = 'chronon_module_marker'

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def worker(arg1, arg2):
    local_value = arg1 + arg2
    sock.sendall(b'ready\n')
    time.sleep(30)
    return local_value

worker(21, 21)
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        // WHEN
        let output = run_chronon(&["dump", "-p", &fixture.pid().to_string(), "--locals"]);

        // THEN
        assert_chronon_success(&output, "Dump with --locals");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("Arguments:"),
            "Dump --locals output should contain Arguments section.\nGot: {}",
            preview(&combined, 1200)
        );
        assert!(
            combined.contains("Locals:"),
            "Dump --locals output should contain Locals section.\nGot: {}",
            preview(&combined, 1200)
        );
        assert!(
            combined.contains("arg1"),
            "Dump --locals output should include argument names.\nGot: {}",
            preview(&combined, 1200)
        );
        assert!(
            combined.contains("local_value"),
            "Dump --locals output should include local variable names.\nGot: {}",
            preview(&combined, 1200)
        );
        assert!(
            combined.contains("Globals:") && combined.contains("module_marker"),
            "Dump --locals output should include module globals.\nGot: {}",
            preview(&combined, 1200)
        );
    }

    #[test]
    fn test_dump_thread_info() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time, threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

barrier = threading.Barrier(3)

def worker():
    barrier.wait()
    time.sleep(30)

t1 = threading.Thread(target=worker, name='Worker1')
t2 = threading.Thread(target=worker, name='Worker2')
t1.start()
t2.start()
barrier.wait()
sock.sendall(b'ready\n')
t1.join()
t2.join()
"
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");

        // WHEN
        let output = run_chronon(&["dump", "-p", &fixture.pid().to_string()]);

        // THEN
        assert_chronon_success(&output, "Dump multi-threaded");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("worker"),
            "Dump should show 'worker' function in thread stacks.\nGot: {}",
            preview(&combined, 1000)
        );
        #[cfg(target_os = "linux")]
        {
            let first_thread_id =
                first_dump_thread_id(&combined).expect("Dump should contain a thread header");
            assert_eq!(
                first_thread_id,
                fixture.pid() as u64,
                "Dump should show the primary thread first when threads have equal activity.\nGot: {}",
                preview(&combined, 1000)
            );
        }
    }

    #[test]
    fn test_dump_invalid_pid() {
        let output = run_chronon(&["dump", "-p", "999999999"]);
        assert!(!output.status.success(), "Dump should fail for invalid PID");
        assert_output_contains_any(
            &output,
            &[
                "does not exist",
                "could not find a live process",
                "still running",
            ],
            "Invalid dump PID should be reported as a missing process",
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn test_dump_non_python_pid_falls_back_to_native_only() {
        let (child, _temp_dir) = spawn_native_sleeper();
        let pid = child.id();
        let _guard = scopeguard::guard(child, |mut c| {
            let _ = c.kill();
            let _ = c.wait();
        });

        let output = run_chronon(&["dump", "--native", "-p", &pid.to_string()]);

        assert_chronon_success(&output, "Native-only dump fallback for non-Python process");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        // The dump should succeed for a non-Python process when --native is set,
        // either with a "native-only" fallback note or by silently producing native frames.
        assert!(
            combined.contains("native") || combined.contains("Thread"),
            "Dump should fall back to native-only mode.\nGot: {combined}"
        );
        assert!(
            !combined.contains("No complete stack trace found after"),
            "Native-only fallback should not exhaust the retry loop.\nGot: {combined}"
        );
        assert!(
            combined.contains("Thread"),
            "Native-only fallback should render at least one thread.\nGot: {combined}"
        );
        assert!(
            combined.lines().any(|line| line.contains(" [")),
            "Native-only fallback should render at least one native frame.\nGot: {combined}"
        );
    }
}

mod importlib_filters {
    use super::*;

    /// Unique func name in the imported module. Assertions key on this rather
    /// than `slow_init` so the filename substring can't satisfy the check.
    const PARK_MARKER: &str = "park_inside_import_test_marker";

    /// Spawn a Python process parked inside `import slow_init` so the parent
    /// thread stays in `_find_and_load_unlocked`. `slow_init.py` lives in the
    /// PythonFixture-owned tempdir so cleanup happens on Drop even on SIGKILL.
    fn setup_python_blocked_in_import(sleep_secs: u64) -> (PythonFixture, TcpStream) {
        let (listener, port) = create_server_socket_ephemeral();
        // A launcher may enable lazy imports, which turns `import slow_init`
        // into a no-op until something touches an attribute, after which the
        // body runs outside the importlib bootstrap. Disable lazy imports so
        // the module body executes under `_find_and_load_unlocked` where the
        // test expects it.
        let script = format!(
            r#"
try:
    import _imp
    _imp._disable_lazy_imports()
except (ImportError, AttributeError):
    pass

import sys, os

here = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, here)
with open(os.path.join(here, 'slow_init.py'), 'w') as f:
    f.write(
        "import socket, time\n"
        "def {marker}():\n"
        "    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n"
        "    sock.connect(('localhost', {port}))\n"
        "    sock.sendall(b'ready\\n')\n"
        "    time.sleep({sleep_secs})\n"
        "{marker}()\n"
    )

import slow_init
"#,
            port = port,
            sleep_secs = sleep_secs,
            marker = PARK_MARKER,
        );
        let fixture = PythonFixture::spawn_script(&script);
        let mut stream = accept_with_timeout(&listener).expect("Accept failed");
        wait_for_signal(&mut stream, b"ready").expect("Signal failed");
        (fixture, stream)
    }

    #[test]
    fn test_dump_baseline_inserts_synthetic_imports() {
        // Baseline behavior: import tracking is on by default, so dump
        // shows the synthetic `<import slow_init>` frame and the
        // underlying `_find_and_load_unlocked` tower is hidden.
        let (fixture, _stream) = setup_python_blocked_in_import(30);

        let output = run_chronon(&["dump", "-p", &fixture.pid().to_string()]);

        assert_chronon_success(&output, "Baseline dump");
        let combined = combined_output(&output);
        assert!(combined.contains("<import slow_init>"), "{combined}");
        assert!(combined.contains(PARK_MARKER), "{combined}");
        assert!(!combined.contains("_find_and_load_unlocked"), "{combined}");
    }

    #[test]
    fn test_dump_show_importlib_reveals_raw_bootstrap_tower() {
        // --show-importlib opts out of both the synthetic frames and
        // the importlib hiding, so the raw `_find_and_load_unlocked`
        // tower flows through with no synthetic labels.
        let (fixture, _stream) = setup_python_blocked_in_import(30);

        let output = run_chronon(&["dump", "-p", &fixture.pid().to_string(), "--show-importlib"]);

        assert_chronon_success(&output, "Dump --show-importlib");
        let combined = combined_output(&output);
        assert!(combined.contains("_find_and_load_unlocked"), "{combined}");
        assert!(!combined.contains("<import slow_init>"), "{combined}");
    }

    #[test]
    fn test_synthetic_imports_survive_capture_replay_round_trip() {
        // Capture under the default tracking and replay as stackcollapse:
        // the synthetic `<import slow_init>` frame must survive
        // capture → spool → replay, and the bootstrap tower stays gone.
        let (fixture, _stream) = setup_python_blocked_in_import(30);
        let binary_file = NamedTempFile::new().expect("binary tempfile");
        let binary_path = binary_file.path().to_string_lossy().to_string();
        let folded_file = NamedTempFile::new().expect("folded tempfile");
        let folded_path = folded_file.path().to_string_lossy().to_string();

        let run_output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-f",
            "binary",
            "-o",
            &binary_path,
            "-d",
            "2",
        ]);
        assert_chronon_success(&run_output, "Capture default tracking to binary");
        let replay_output = run_chronon(&[
            "replay",
            &binary_path,
            "-f",
            "stackcollapse",
            "-o",
            &folded_path,
        ]);
        assert_chronon_success(&replay_output, "Replay binary as stackcollapse");

        let content = std::fs::read_to_string(&folded_path).expect("read folded");
        assert!(!content.is_empty(), "{content}");
        assert!(content.contains("<import slow_init>"), "{content}");
        assert!(!content.contains("_find_and_load_unlocked"), "{content}");
    }

    #[test]
    fn test_replay_hide_importlib_strips_bootstrap_from_show_importlib_capture() {
        // Capture with the raw view: the binary carries
        // `_find_and_load_unlocked` frames. Then ask replay's
        // `--hide-importlib` to strip them at replay time.
        let (fixture, _stream) = setup_python_blocked_in_import(30);
        let binary_file = NamedTempFile::new().expect("binary tempfile");
        let binary_path = binary_file.path().to_string_lossy().to_string();
        let folded_file = NamedTempFile::new().expect("folded tempfile");
        let folded_path = folded_file.path().to_string_lossy().to_string();

        let run_output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-f",
            "binary",
            "-o",
            &binary_path,
            "-d",
            "2",
            "--show-importlib",
        ]);
        assert_chronon_success(&run_output, "Capture --show-importlib to binary");
        let replay_output = run_chronon(&[
            "replay",
            &binary_path,
            "-f",
            "stackcollapse",
            "-o",
            &folded_path,
            "--hide-importlib",
        ]);
        assert_chronon_success(&replay_output, "Replay --hide-importlib");

        let content = std::fs::read_to_string(&folded_path).expect("read folded");
        assert!(content.contains(PARK_MARKER), "{content}");
        assert!(
            !content.contains("_find_and_load_unlocked"),
            "importlib bootstrap must be dropped from stackcollapse: {content}"
        );
    }
}

mod run_stats_command {
    use super::*;

    #[test]
    fn test_run_show_stats_includes_unwinder_and_error_sections() {
        let (fixture, _stream) = setup_python_with_socket(30);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "-o",
            &output_path,
            "--show-stats",
        ]);

        assert_chronon_success(&output, "Run --show-stats");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .to_lowercase();
        assert!(
            combined.contains("profiling statistics"),
            "run --show-stats should include the profiling summary.\nGot: {combined}"
        );
        assert!(
            combined.contains("basic statistics"),
            "run --show-stats should include basic statistics.\nGot: {combined}"
        );
        assert!(
            combined.contains("performance metrics"),
            "run --show-stats should include performance metrics.\nGot: {combined}"
        );
        assert!(
            combined.contains("wall time"),
            "run --show-stats should include wall time.\nGot: {combined}"
        );
        assert!(
            combined.contains("average call time"),
            "run --show-stats should include average call time.\nGot: {combined}"
        );
        assert!(
            combined.contains("target stopped % of runtime"),
            "run --show-stats should include target stopped percentage.\nGot: {combined}"
        );
        assert!(
            combined.contains("estimated stop-induced slowdown"),
            "run --show-stats should include slowdown estimate.\nGot: {combined}"
        );
        assert!(
            combined.contains("profiler work breakdown"),
            "run --show-stats should include the profiler work breakdown.\nGot: {combined}"
        );
        assert!(
            combined.contains("python unwind"),
            "run --show-stats should include the python unwind phase.\nGot: {combined}"
        );
        assert!(
            combined.contains("other"),
            "run --show-stats should include the residual other bucket.\nGot: {combined}"
        );
        assert!(
            combined.contains("unwinder statistics"),
            "run --show-stats should include unwinder statistics.\nGot: {combined}"
        );
        assert!(
            combined.contains("frame cache"),
            "run --show-stats should include frame-cache statistics.\nGot: {combined}"
        );
        assert!(
            combined.contains("memory"),
            "run --show-stats should include memory statistics.\nGot: {combined}"
        );
        assert!(
            combined.contains("failed sample statistics"),
            "run --show-stats should keep failed-sample statistics.\nGot: {combined}"
        );
    }

    #[test]
    fn test_run_quiet_suppresses_final_output_summary() {
        let (fixture, _stream) = setup_python_with_socket(30);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "-o",
            &output_path,
            "--quiet",
        ]);

        assert_chronon_success(&output, "Run --quiet");
        assert_svg_output(&output_path);
        assert_stderr_not_contains_any(
            &output,
            &[
                "Wrote profile to",
                "Attaching to process",
                "Profiling",
                "Collected ",
                "Writing to ",
            ],
            "quiet run should suppress status, progress, and summary output",
        );
    }

    #[test]
    fn test_run_quiet_overrides_show_stats_output() {
        let (fixture, _stream) = setup_python_with_socket(30);
        let temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_file.path().to_string_lossy().to_string();

        let output = run_chronon(&[
            "run",
            "-p",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "-o",
            &output_path,
            "--quiet",
            "--show-stats",
        ]);

        assert_chronon_success(&output, "Run --quiet --show-stats");
        assert_svg_output(&output_path);
        assert_stderr_not_contains_any(
            &output,
            &[
                "Wrote profile to",
                "Profiling Statistics",
                "Unwinder Statistics",
            ],
            "quiet should suppress the summary and stats even when --show-stats is passed",
        );
    }
}

mod run_spawn_process {
    use super::*;
    #[cfg(unix)]
    use common::{read_line_with_timeout, ChildWaitTimeout, CONTROL_POLL_INTERVAL};
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::Child;
    use std::thread::JoinHandle;

    #[cfg(unix)]
    const NATIVE_CONTROL_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(360);
    #[cfg(unix)]
    const SNAPSHOT_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
    const BINARY_CONTROL_DURATION_SECS: &str = "600";
    const BINARY_CONTROL_TARGET_SLEEP_SECS: u64 = 600;
    const EXEC_REPLACEMENT_SETUP: &str = "os.setpgid(0,0); null=os.open(os.devnull,os.O_WRONLY); os.dup2(null,1); os.dup2(null,2); os.close(null);";

    fn spawn_pipe_reader<R>(mut handle: Option<R>) -> JoinHandle<std::io::Result<Vec<u8>>>
    where
        R: Read + Send + 'static,
    {
        std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            if let Some(ref mut h) = handle {
                h.read_to_end(&mut bytes)?;
            }
            Ok(bytes)
        })
    }

    fn join_pipe_reader(
        name: &'static str,
        handle: JoinHandle<std::io::Result<Vec<u8>>>,
    ) -> std::io::Result<Vec<u8>> {
        handle
            .join()
            .map_err(|_| std::io::Error::other(format!("{name} reader thread panicked")))?
    }

    #[cfg(unix)]
    fn kill_process_group(pid: u32) {
        // SAFETY: negative pid targets the child process group created by the test helper.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }

    struct SpawnedChronon {
        child: Option<Child>,
    }

    impl SpawnedChronon {
        fn wait_for_path_or_panic(
            mut self,
            path: &std::path::Path,
            timeout: std::time::Duration,
            context: &str,
        ) -> Self {
            let start = std::time::Instant::now();
            while !path.exists() {
                if self
                    .child
                    .as_mut()
                    .expect("child already consumed")
                    .try_wait()
                    .expect("Failed to poll chronon")
                    .is_some()
                {
                    let output = self
                        .wait_with_output()
                        .expect("Failed to collect chronon output");
                    panic!(
                        "{context}: chronon exited before creating {} with status {}\nstdout:\n{}\nstderr:\n{}",
                        path.display(),
                        output.status,
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr),
                    );
                }
                assert!(
                    start.elapsed() < timeout,
                    "{context}: timed out waiting for path {}",
                    path.display()
                );
                std::thread::sleep(CONTROL_POLL_INTERVAL);
            }
            self
        }

        fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
            let mut child = self.child.take().expect("child already consumed");
            let pid = child.id();

            // Drain both pipes concurrently so chronon cannot block on a full
            // stdout/stderr buffer before it exits.
            let stdout_reader = spawn_pipe_reader(child.stdout.take());
            let stderr_reader = spawn_pipe_reader(child.stderr.take());

            // Wait for chronon itself to exit.
            let status = child.wait()?;

            // Kill the entire process group to clean up any grandchildren
            // (e.g. `sleep 30` from an exec chain test) that may have
            // inherited the piped stdout/stderr file descriptors.  Without
            // this, read_to_end below would block until those grandchildren
            // exit on their own.
            #[cfg(unix)]
            kill_process_group(pid);

            let stdout_bytes = join_pipe_reader("stdout", stdout_reader)?;
            let stderr_bytes = join_pipe_reader("stderr", stderr_reader)?;

            Ok(std::process::Output {
                status,
                stdout: stdout_bytes,
                stderr: stderr_bytes,
            })
        }

        #[cfg(unix)]
        fn wait_with_output_timeout(
            mut self,
            timeout: std::time::Duration,
            stream: Option<TcpStream>,
        ) -> std::io::Result<Option<std::process::Output>> {
            let mut child = self.child.take().expect("child already consumed");
            let pid = child.id();

            let stdout_reader = spawn_pipe_reader(child.stdout.take());
            let stderr_reader = spawn_pipe_reader(child.stderr.take());

            let status = child.wait_timeout(timeout)?;
            // Release inherited output pipes if the recorder exited unexpectedly.
            drop(stream);
            let Some(status) = status else {
                kill_process_group(pid);
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Ok(None);
            };

            kill_process_group(pid);

            let stdout_bytes = join_pipe_reader("stdout", stdout_reader)?;
            let stderr_bytes = join_pipe_reader("stderr", stderr_reader)?;

            Ok(Some(std::process::Output {
                status,
                stdout: stdout_bytes,
                stderr: stderr_bytes,
            }))
        }
    }

    impl Drop for SpawnedChronon {
        fn drop(&mut self) {
            let Some(child) = self.child.as_mut() else {
                return;
            };
            // Kill the entire process group (chronon + any children/grandchildren).
            #[cfg(unix)]
            kill_process_group(child.id());
            #[cfg(not(unix))]
            {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }

    fn find_executable(name: &str) -> Option<PathBuf> {
        #[cfg(unix)]
        fn is_executable(path: &std::path::Path) -> bool {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        }

        #[cfg(not(unix))]
        fn is_executable(path: &std::path::Path) -> bool {
            path.is_file()
        }

        let path_var = std::env::var_os("PATH")?;
        std::env::split_paths(&path_var)
            .map(|dir| dir.join(name))
            .find(|p| p.is_file() && is_executable(p))
    }

    fn require_executable(name: &str, context: &str) -> Option<PathBuf> {
        let executable = find_executable(name);
        if executable.is_none() {
            if should_enforce_tool_presence_in_ci() {
                panic!("Missing required executable '{name}' in CI");
            }
            eprintln!("Skipping {context}: '{name}' not found in PATH");
        }
        executable
    }

    fn should_enforce_tool_presence_in_ci() -> bool {
        std::env::var("CI").is_ok_and(|v| {
            let lowered = v.to_ascii_lowercase();
            lowered == "1" || lowered == "true" || lowered == "yes"
        })
    }

    fn write_script(path: &std::path::Path, body: &str) {
        std::fs::write(path, body)
            .unwrap_or_else(|e| panic!("Failed to write {}: {e}", path.display()));
    }

    #[cfg(unix)]
    fn write_executable_script(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;

        write_script(path, body);
        let mut permissions = std::fs::metadata(path)
            .unwrap_or_else(|e| panic!("Failed to stat {}: {e}", path.display()))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions)
            .unwrap_or_else(|e| panic!("Failed to chmod {}: {e}", path.display()));
    }

    fn escape_single_quoted_literal(value: &str) -> String {
        value.replace('\\', "\\\\").replace('\'', "\\'")
    }

    fn spawn_chronon_run_with_options(
        extra_args: &[&str],
        output_path: &str,
        duration_secs: &str,
        command: &[&str],
    ) -> SpawnedChronon {
        let mut cmd = Command::new(chronon_binary_path());
        cmd.arg("run");
        // Default to a stress-resilient startup timeout. chronon's built-in
        // default (500 ms) is enough for an idle workstation but trips under
        // CI CPU pressure while libpython loads in the spawned target. Tests
        // that explicitly set their own `--startup-timeout` win.
        if !extra_args.contains(&"--startup-timeout") {
            cmd.args(STRESS_RESILIENT_STARTUP_ARGS);
        }
        cmd.args(extra_args)
            .arg("-o")
            .arg(output_path)
            .arg("-d")
            .arg(duration_secs)
            .arg("--")
            .args(command)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Put chronon in its own process group so wait_with_output() can
        // kill the entire group (including grandchildren that may hold
        // inherited pipe FDs open).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let child = cmd.spawn().expect("Failed to spawn chronon");
        SpawnedChronon { child: Some(child) }
    }

    fn spawn_chronon_run(
        output_path: &str,
        duration_secs: &str,
        command: &[&str],
    ) -> SpawnedChronon {
        spawn_chronon_run_with_options(&[], output_path, duration_secs, command)
    }

    fn wait_for_ready_or_panic(
        listener: &TcpListener,
        connect_context: &str,
        ready_context: &str,
    ) -> TcpStream {
        let mut stream = accept_with_timeout(listener).expect(connect_context);
        wait_for_signal(&mut stream, b"ready").expect(ready_context);
        stream
    }

    fn parse_ready_pid(response: &[u8]) -> i32 {
        let response = String::from_utf8_lossy(response);
        response
            .lines()
            .find(|line| line.starts_with("ready:"))
            .and_then(|line| line.strip_prefix("ready:"))
            .map(str::trim)
            .and_then(|pid| pid.parse::<i32>().ok())
            .unwrap_or_else(|| panic!("Failed to parse ready pid from response: {response:?}"))
    }

    fn wait_for_ready_pid_or_panic(
        listener: &TcpListener,
        connect_context: &str,
        ready_context: &str,
    ) -> i32 {
        let mut stream = accept_with_timeout(listener).expect(connect_context);
        let response = wait_for_signal(&mut stream, b"\n").expect(ready_context);
        parse_ready_pid(&response)
    }

    fn is_binary_run_args(extra_args: &[&str]) -> bool {
        extra_args.windows(2).any(|w| w == ["-f", "binary"])
    }

    #[cfg(unix)]
    fn wait_for_snapshot_with_function(
        stream: &mut std::os::unix::net::UnixStream,
        reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>,
        expected_func: &str,
        timeout: std::time::Duration,
        context: &str,
    ) -> std::path::PathBuf {
        let start = std::time::Instant::now();
        let mut attempts = 0usize;
        let mut reply = String::new();
        let mut last_snapshot_path: Option<std::path::PathBuf> = None;
        let mut last_snapshot_summary: Option<super::ProfileSummary> = None;

        loop {
            attempts += 1;
            stream
                .write_all(b"snapshot\n")
                .expect("Failed to write snapshot command");
            stream.flush().expect("Failed to flush snapshot command");

            let remaining = timeout.saturating_sub(start.elapsed());
            let snapshot_ctx = format!("{context}: snapshot reply (attempt {attempts})");
            read_line_with_timeout(reader, &mut reply, remaining, &snapshot_ctx);

            if reply.starts_with("ok snapshot ") {
                let snapshot_path = std::path::PathBuf::from(
                    reply
                        .trim_end()
                        .strip_prefix("ok snapshot ")
                        .expect("snapshot prefix"),
                );
                let canonical_path = std::fs::canonicalize(&snapshot_path).unwrap_or(snapshot_path);
                let summary = super::binary_profile_summary(&canonical_path, expected_func);
                if summary.matching_samples > 0 {
                    return canonical_path;
                }
                last_snapshot_summary = Some(summary);
                last_snapshot_path = Some(canonical_path);
            } else {
                assert!(
                    reply.starts_with("err snapshot "),
                    "{context}: unexpected snapshot reply: {reply:?}"
                );
            }

            if start.elapsed() >= timeout {
                let last_path = last_snapshot_path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "<none>".to_string());
                let last_summary = last_snapshot_summary
                    .as_ref()
                    .map(|s| {
                        format!(
                            "last snapshot samples={} matching={} preview={}",
                            s.total_samples, s.matching_samples, s.preview
                        )
                    })
                    .unwrap_or_else(|| "last snapshot summary unavailable".to_string());
                panic!(
                    "{context}: timed out waiting for snapshot containing '{expected_func}' after {attempts} attempts; last_snapshot={last_path}; {last_summary}"
                );
            }

            // Native spawn tests in CI can take over a second to accumulate a
            // post-startup sample. Retrying every poll tick resets the
            // collector too aggressively and keeps flushing startup-only data.
            std::thread::sleep(SNAPSHOT_RETRY_INTERVAL);
        }
    }

    #[cfg(unix)]
    fn open_control_fifo(path: &Path, context: &str) -> std::fs::File {
        common::retry_with_backoff(9, || {
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
        })
        .expect(context)
    }

    #[cfg(unix)]
    fn wait_for_controlled_exit_or_panic(
        child: SpawnedChronon,
        timeout: std::time::Duration,
        context: &str,
    ) -> std::process::Output {
        match child
            .wait_with_output_timeout(timeout, None)
            .expect("Failed waiting for chronon with timeout")
        {
            Some(output) => output,
            None => panic!("{context}: timed out waiting for chronon to exit"),
        }
    }

    /// Run the control-socket ceremony for a binary-format spawned test:
    /// wait for the control socket, connect, poll snapshots until the expected
    /// function appears, send stop, and assert the output.
    #[cfg(unix)]
    fn run_binary_control_ceremony(
        child: SpawnedChronon,
        control_path: &std::path::Path,
        output_path: &std::path::Path,
        context: &str,
    ) {
        let readiness_started = std::time::Instant::now();
        let child =
            child.wait_for_path_or_panic(control_path, NATIVE_CONTROL_WAIT_TIMEOUT, context);
        let mut stream = common::connect_unix_with_retry(
            control_path,
            NATIVE_CONTROL_WAIT_TIMEOUT.saturating_sub(readiness_started.elapsed()),
            context,
        );
        stream
            .set_read_timeout(Some(CONTROL_POLL_INTERVAL))
            .expect("set control read timeout");
        let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone control stream"));

        let _snapshot_path = wait_for_snapshot_with_function(
            &mut stream,
            &mut reader,
            PROFILED_FUNC_NAME,
            NATIVE_CONTROL_WAIT_TIMEOUT,
            context,
        );

        stream.write_all(b"stop\n").expect("write stop");
        stream.flush().expect("flush stop");

        let mut stop_reply = String::new();
        read_line_with_timeout(
            &mut reader,
            &mut stop_reply,
            NATIVE_CONTROL_WAIT_TIMEOUT,
            &format!("{context}: stop reply"),
        );
        assert!(
            stop_reply.starts_with("ok stop"),
            "{context}: unexpected stop reply: {stop_reply:?}"
        );

        let output = wait_for_controlled_exit_or_panic(child, NATIVE_CONTROL_WAIT_TIMEOUT, context);
        assert_chronon_success(&output, context);
        super::assert_binary_output_has_function(output_path, PROFILED_FUNC_NAME);
    }

    fn assert_post_init_exec_finalizes_profile(
        build_inline_code: impl FnOnce(u16) -> String,
        connect_context: &str,
        ready_context: &str,
    ) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = TempDir::new().expect("profile directory");
        let output_path = temp_dir.path().join("profile.svg").display().to_string();
        let control_path = temp_dir.path().join("control.fifo");
        let control_spec = format!("fifo:{}", control_path.display());
        let inline_code = build_inline_code(port);

        let child = spawn_chronon_run_with_options(
            &["--control", &control_spec],
            &output_path,
            "30",
            &[&python, "-c", &inline_code],
        );
        let mut stream = wait_for_ready_or_panic(&listener, connect_context, ready_context);
        // Keep Python alive until initialization and a sample have completed.
        // FIFO readiness alone precedes sampling and can leave the SVG empty.
        let timeout = std::time::Duration::from_secs(30);
        common::wait_for_path(&control_path, timeout, "exec control FIFO");
        let mut control = open_control_fifo(&control_path, "open exec control FIFO");
        let started = std::time::Instant::now();
        while !std::fs::read_dir(temp_dir.path()).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            path != Path::new(&output_path)
                && path.extension().is_some_and(|extension| extension == "svg")
                && std::fs::read_to_string(path).is_ok_and(|text| text.contains("<svg"))
        }) {
            assert!(started.elapsed() < timeout, "no sample before exec");
            control
                .write_all(b"snapshot\n")
                .expect("request exec snapshot");
            std::thread::sleep(SNAPSHOT_RETRY_INTERVAL);
        }
        stream
            .write_all(b"x")
            .expect("Failed to signal python exec transition");

        let output = child
            .wait_with_output()
            .expect("Failed to wait for chronon");

        assert_chronon_success(
            &output,
            "Run should finish the profile when the target execs",
        );
        assert_svg_output(&output_path);
    }

    fn run_spawn_test(
        extra_args: &[&str],
        context: &str,
        temp_dir: &tempfile::TempDir,
        listener: &TcpListener,
        command: &[&str],
        connect_context: &str,
        ready_context: &str,
    ) {
        let is_binary_run = is_binary_run_args(extra_args);
        if is_binary_run {
            #[cfg(unix)]
            {
                let output_path = temp_dir.path().join("profile.bin");
                let control_path = temp_dir.path().join("chronon.sock");
                let control_spec = format!("unix:{}", control_path.display());
                let mut run_args = extra_args.to_vec();
                run_args.extend(["--control", control_spec.as_str()]);

                let child = spawn_chronon_run_with_options(
                    &run_args,
                    output_path.to_str().unwrap(),
                    BINARY_CONTROL_DURATION_SECS,
                    command,
                );
                let _stream = wait_for_ready_or_panic(listener, connect_context, ready_context);

                run_binary_control_ceremony(child, &control_path, &output_path, context);
            }
            #[cfg(not(unix))]
            unreachable!("binary spawn tests require unix control sockets");
        } else {
            let temp_output = NamedTempFile::new().expect("Failed to create temp file");
            let output_path = temp_output.path().to_string_lossy().to_string();

            let start = std::time::Instant::now();
            let child = spawn_chronon_run_with_options(extra_args, &output_path, "2", command);
            let _stream = wait_for_ready_or_panic(listener, connect_context, ready_context);

            let output = child
                .wait_with_output()
                .expect("Failed to wait for chronon");
            let elapsed = start.elapsed();

            assert_profile_output(&output, elapsed, &output_path, extra_args, context);
        }
    }

    fn assert_spawn_python_script_with_options(extra_args: &[&str], context: &str) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let script_path = temp_dir.path().join("test_script.py");
        let sleep_secs = if is_binary_run_args(extra_args) {
            BINARY_CONTROL_TARGET_SLEEP_SECS
        } else {
            30
        };
        std::fs::write(
            &script_path,
            socket_ready_profiled_sleep_script(port, sleep_secs),
        )
        .expect("Failed to write script");

        run_spawn_test(
            extra_args,
            context,
            &temp_dir,
            &listener,
            &[&python, script_path.to_str().unwrap()],
            "Python script did not connect",
            "Python script did not send ready",
        );
    }

    #[cfg(unix)]
    fn assert_spawn_executable_python_script_with_options(extra_args: &[&str], context: &str) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let script_path = temp_dir.path().join("test_script.py");
        let script = format!(
            "#!{python}\n{}",
            socket_ready_profiled_sleep_script(port, 30)
        );
        write_executable_script(&script_path, &script);

        run_spawn_test(
            extra_args,
            context,
            &temp_dir,
            &listener,
            &[script_path.to_str().unwrap()],
            "Executable Python script did not connect",
            "Executable Python script did not send ready",
        );
    }

    fn assert_quiet_spawn_python_script(context: &str) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let script_path = temp_dir.path().join("test_script.py");
        std::fs::write(&script_path, socket_ready_profiled_sleep_script(port, 30))
            .expect("Failed to write script");

        let temp_output = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_output.path().to_string_lossy().to_string();

        let start = std::time::Instant::now();
        let child = spawn_chronon_run_with_options(
            &["--quiet"],
            &output_path,
            "2",
            &[&python, script_path.to_str().unwrap()],
        );
        let _stream = wait_for_ready_or_panic(
            &listener,
            "Quiet Python script did not connect",
            "Quiet Python script did not send ready",
        );

        let output = child
            .wait_with_output()
            .expect("Failed to wait for chronon");
        let elapsed = start.elapsed();

        assert_chronon_success(&output, context);
        assert_profile_elapsed(&output, elapsed, context);
        assert_svg_output(&output_path);
        assert_svg_has_python_frames(&output_path);
        assert_stderr_not_contains_any(
            &output,
            &[
                "Wrote profile to",
                "Running:",
                "Attaching to process",
                "Profiling",
            ],
            "quiet spawn should suppress status, progress, and summary output",
        );
    }

    fn assert_spawn_trampoline_exec_chain_with_options(extra_args: &[&str], context: &str) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let (step1_path, temp_dir) = build_native_program(
            "exec_forwarder.c",
            "#include <unistd.h>\n\
             int main(int argc, char **argv) {\n\
                 if (argc < 2) return 2;\n\
                 execv(argv[1], &argv[1]);\n\
                 return 127;\n\
             }\n",
        );
        let step2_path = temp_dir.path().join("exec_forwarder_2");
        std::fs::copy(&step1_path, &step2_path).expect("Failed to copy exec forwarder");
        let script_path = temp_dir.path().join("test_script.py");
        let sleep_secs = if is_binary_run_args(extra_args) {
            BINARY_CONTROL_TARGET_SLEEP_SECS
        } else {
            30
        };
        std::fs::write(
            &script_path,
            socket_ready_profiled_sleep_script(port, sleep_secs),
        )
        .expect("Failed to write trampoline python script");

        run_spawn_test(
            extra_args,
            context,
            &temp_dir,
            &listener,
            &[
                step1_path.to_str().unwrap(),
                step2_path.to_str().unwrap(),
                &python,
                script_path.to_str().unwrap(),
            ],
            "Trampoline Python process did not connect",
            "Trampoline Python process did not send ready",
        );
    }

    fn assert_spawn_forking_native_wrapper_with_options(extra_args: &[&str], context: &str) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let (wrapper_path, temp_dir) = build_forking_wrapper();
        let script_path = temp_dir.path().join("test_script.py");
        let sleep_secs = if is_binary_run_args(extra_args) {
            BINARY_CONTROL_TARGET_SLEEP_SECS
        } else {
            30
        };
        std::fs::write(
            &script_path,
            socket_ready_profiled_sleep_script(port, sleep_secs),
        )
        .expect("Failed to write wrapped Python script");

        run_spawn_test(
            extra_args,
            context,
            &temp_dir,
            &listener,
            &[
                wrapper_path.to_str().unwrap(),
                &python,
                script_path.to_str().unwrap(),
            ],
            "Forked wrapper Python process did not connect",
            "Forked wrapper Python process did not send ready",
        );
    }

    fn assert_subprocess_wrapper_exec_chain_with_delay(
        delay_secs: &str,
        extra_run_args: &[&str],
        context: &str,
    ) {
        let Some(shell) = require_executable("sh", context) else {
            return;
        };

        let python = common::python_path();
        let python_escaped = escape_single_quoted_literal(&python);
        let shell_escaped = escape_single_quoted_literal(&shell.to_string_lossy());
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let output_path = temp_dir.path().join("profile.svg");
        let wrapper_path = temp_dir.path().join("wrapper.sh");
        let root_script_path = temp_dir.path().join("root_script.py");
        let child_script_path = temp_dir.path().join("child_script.py");
        let wrapper_escaped = escape_single_quoted_literal(&wrapper_path.to_string_lossy());
        let child_script_escaped =
            escape_single_quoted_literal(&child_script_path.to_string_lossy());

        std::fs::write(
            &child_script_path,
            r"
import time

def profiled_sleep():
    time.sleep(30)

profiled_sleep()
",
        )
        .expect("Failed to write subprocess child script");

        let wrapper = format!(
            "#!/bin/sh\n\
             PYTHON_BIN=\"$1\"\n\
             SCRIPT_PATH=\"$2\"\n\
             sleep {delay_secs}\n\
             exec \"$PYTHON_BIN\" \"$SCRIPT_PATH\"\n",
        );
        write_script(&wrapper_path, &wrapper);

        // Report the wrapper PID before it executes Python. `exec` keeps the
        // PID, so Chronon must update the child without losing its history.
        let root_script = format!(
            "import socket, subprocess, time\n\
             sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n\
             sock.connect(('127.0.0.1', {port}))\n\
             child = subprocess.Popen(\n\
                 ['{shell_escaped}', '{wrapper_escaped}', '{python_escaped}', '{child_script_escaped}'],\n\
                 stdout=subprocess.DEVNULL,\n\
                 stderr=subprocess.DEVNULL,\n\
             )\n\
             sock.sendall(f'ready:{{child.pid}}\\n'.encode())\n\
             time.sleep(30)\n"
        );
        std::fs::write(&root_script_path, root_script).expect("Failed to write root script");

        let output_path_str = output_path.to_string_lossy().to_string();
        let control_path = temp_dir.path().join("control.fifo");
        let control_spec = format!("fifo:{}", control_path.display());
        let mut run_args = extra_run_args.to_vec();
        run_args.extend(["--control", &control_spec]);
        let child = spawn_chronon_run_with_options(
            &run_args,
            &output_path_str,
            "30",
            &[&python, root_script_path.to_str().unwrap()],
        );
        let wrapper_pid = wait_for_ready_pid_or_panic(
            &listener,
            "Wrapper parent process did not connect",
            "Wrapper parent process did not send ready pid",
        );

        // Wait for a captured child frame before stopping, and drain both pipes
        // while requesting snapshots so profiler diagnostics cannot block it.
        let timeout = std::time::Duration::from_secs(30);
        let output = std::thread::scope(|scope| {
            let output = scope.spawn(|| wait_for_controlled_exit_or_panic(child, timeout, context));
            let mut control = open_control_fifo(&control_path, "open subprocess control FIFO");
            wait_for_subprocess_sample(&mut control, temp_dir.path(), wrapper_pid, context);
            control.write_all(b"stop\n").unwrap();
            output.join().unwrap()
        });

        let quiet = extra_run_args.contains(&"--quiet");

        assert_chronon_success(&output, context);
        assert_svg_output(&output_path_str);

        if quiet {
            assert_stderr_not_contains_any(
                &output,
                &[
                    "Wrote profile to",
                    "Subprocess summary:",
                    "Subprocess tracking enabled",
                    "Tracking subprocess",
                    "Attached subprocess",
                ],
                "quiet subprocess tracking should suppress info and summary lines",
            );
        } else {
            assert_stderr_contains(
                &output,
                "Subprocess summary:",
                "stderr should include a subprocess summary",
            );
            assert_stderr_contains(
                &output,
                "Subprocess tracking enabled (python attach; --mode wall; Python children only; grace 30s)",
                "stderr should describe subprocess tracking mode",
            );
            assert_stderr_contains(
                &output,
                &format!("Tracking subprocess {wrapper_pid}"),
                "stderr should show subprocess discovery",
            );
            assert_stderr_contains(
                &output,
                &format!("Attached subprocess {wrapper_pid} (python)"),
                "stderr should show pid-aware subprocess attach success",
            );
            assert_stderr_not_contains(
                &output,
                "\u{1b}[2K",
                "stderr should not include raw clear-line escape sequences when piped",
            );
        }

        let subprocess_output = chronon_process::children::subprocess_output_path(
            &output_path_str,
            chronon_process::Pid::from_raw(wrapper_pid),
        );
        assert_svg_output(&subprocess_output);
        assert_svg_has_python_frames(&subprocess_output);
        super::assert_file_contains(
            &subprocess_output,
            PROFILED_FUNC_NAME,
            "subprocess profile should contain Python child function",
        );
    }

    fn assert_subprocess_followed_through_shell(orphan: bool, context: &str) {
        let Some(shell) = require_executable("sh", context) else {
            return;
        };

        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let output_path = temp_dir.path().join("profile.svg");
        let child_script_path = temp_dir.path().join("child_script.py");
        write_script(
            &child_script_path,
            "import time\ndef profiled_sleep():\n    time.sleep(30)\nprofiled_sleep()\n",
        );

        let shell_tail = if orphan { "" } else { "wait \"$worker\"" };
        let wait_for_launcher = if orphan { "launcher.wait()" } else { "" };
        let root_script = format!(
            r#"
import os, shlex, socket, subprocess, sys, time

os.setpgrp()
command = shlex.join([sys.executable, {child_script:?}])
command += ' & worker=$!; echo "$worker"; ' + {shell_tail:?}
launcher = subprocess.Popen([{shell:?}, '-c', command], stdout=subprocess.PIPE)
worker_pid = int(launcher.stdout.readline())
{wait_for_launcher}
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('127.0.0.1', {port}))
sock.sendall(f'ready:{{worker_pid}}\n'.encode())
time.sleep(30)
"#,
            child_script = child_script_path.to_string_lossy(),
            shell = shell.to_string_lossy(),
        );
        let root = PythonFixture::spawn_script(&root_script);
        scopeguard::defer! { kill_process_group(root.pid() as u32); }
        let python_pid = wait_for_ready_pid_or_panic(
            &listener,
            "Root process did not connect",
            "Root process did not report the worker PID",
        );

        // In the orphan case the shell has been reaped before any discovery
        // poll, so only the inherited process group can identify the worker.
        let output_path_str = output_path.to_string_lossy().to_string();
        let output = run_chronon(&[
            "run",
            "--pid",
            &root.pid().to_string(),
            "--subprocesses",
            "--startup-timeout",
            "10s",
            "-o",
            &output_path_str,
            "-d",
            "3",
        ]);

        assert_chronon_success(&output, context);
        let subprocess_output = chronon_process::children::subprocess_output_path(
            &output_path_str,
            chronon_process::Pid::from_raw(python_pid),
        );
        super::assert_file_contains(&subprocess_output, PROFILED_FUNC_NAME, context);
    }

    fn assert_subprocess_exits_before_attach(extra_run_args: &[&str], context: &str) {
        let Some(shell) = require_executable("sh", context) else {
            return;
        };

        let python = common::python_path();
        let shell_escaped = escape_single_quoted_literal(&shell.to_string_lossy());
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let output_path = temp_dir.path().join("profile.svg");
        let wrapper_path = temp_dir.path().join("wrapper.sh");
        let wrapper_escaped = escape_single_quoted_literal(&wrapper_path.to_string_lossy());
        let root_script_path = temp_dir.path().join("root_script.py");

        // Keep one PID so tree discovery cannot also count a separate sleep child.
        write_script(&wrapper_path, "#!/bin/sh\nexec sleep 0.05\n");

        let root_script = format!(
            "import socket, subprocess\n\
             sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n\
             sock.connect(('127.0.0.1', {port}))\n\
             child = subprocess.Popen(\n\
                 ['{shell_escaped}', '{wrapper_escaped}'],\n\
                 stdout=subprocess.DEVNULL,\n\
                 stderr=subprocess.DEVNULL,\n\
             )\n\
             sock.sendall(f'ready:{{child.pid}}\\n'.encode())\n\
             sock.recv(1)\n"
        );
        std::fs::write(&root_script_path, root_script).expect("Failed to write root script");

        let output_path_str = output_path.to_string_lossy().to_string();
        let child = spawn_chronon_run_with_options(
            extra_run_args,
            &output_path_str,
            "2",
            &[&python, root_script_path.to_str().unwrap()],
        );
        let mut stream =
            accept_with_timeout(&listener).expect("Fast-exit subprocess parent did not connect");
        let response = wait_for_signal(&mut stream, b"\n")
            .expect("Fast-exit subprocess parent did not send ready pid");
        let wrapper_pid = parse_ready_pid(&response);

        let output = child
            .wait_with_output_timeout(std::time::Duration::from_secs(30), Some(stream))
            .expect("Failed to wait for chronon")
            .expect("Chronon did not finish profiling the fast-exit subprocess");

        assert_chronon_success(&output, context);
        assert_stderr_contains(
            &output,
            &format!("Subprocess {wrapper_pid} exited before Chronon could attach (python)"),
            "stderr should soften transient subprocess attach misses",
        );
        if extra_run_args.contains(&"--quiet") {
            assert_stderr_not_contains_any(
                &output,
                &[
                    "Tracking subprocess",
                    "Subprocess tracking enabled",
                    "Subprocess summary:",
                ],
                "quiet subprocess should suppress info and summary lines while keeping warnings",
            );
        } else {
            assert_stderr_contains(
                &output,
                "Subprocess summary: 1 discovered, 0 attached, 1 exited before attach",
                "stderr should count exited-before-attach subprocesses in the summary",
            );
        }
    }

    fn wait_for_subprocess_sample(
        control: &mut std::fs::File,
        directory: &std::path::Path,
        pid: i32,
        context: &str,
    ) {
        let started = std::time::Instant::now();
        loop {
            if std::fs::read_dir(directory).unwrap().any(|entry| {
                let path = entry.unwrap().path();
                path.to_string_lossy().ends_with(&format!(".{pid}.svg"))
                    && std::fs::read_to_string(path)
                        .is_ok_and(|text| text.contains(PROFILED_FUNC_NAME))
            }) {
                return;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "{context}: child frame was never captured"
            );
            control.write_all(b"snapshot\n").unwrap();
            std::thread::sleep(SNAPSHOT_RETRY_INTERVAL);
        }
    }

    fn assert_subprocess_clean_exit_before_shutdown(context: &str) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let output_path = temp_dir.path().join("profile.svg");
        let child_script_path = temp_dir.path().join("child_script.py");
        let root_script_path = temp_dir.path().join("root_script.py");
        let python_escaped = escape_single_quoted_literal(&python);
        let child_script_escaped =
            escape_single_quoted_literal(&child_script_path.to_string_lossy());

        std::fs::write(
            &child_script_path,
            r"
import sys

def profiled_sleep():
    sys.stdin.read()

profiled_sleep()
",
        )
        .expect("Failed to write subprocess child script");

        let root_script = format!(
            "import socket, subprocess\n\
             sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n\
             sock.connect(('127.0.0.1', {port}))\n\
             child = subprocess.Popen(\n\
                 ['{python_escaped}', '{child_script_escaped}'],\n\
                 stdin=subprocess.PIPE,\n\
                 stdout=subprocess.DEVNULL,\n\
                 stderr=subprocess.DEVNULL,\n\
             )\n\
             sock.sendall(f'ready:{{child.pid}}\\n'.encode())\n\
             sock.recv(1)\n\
             child.stdin.close()\n\
             assert child.wait() == 0\n\
             sock.sendall(b'exited')\n\
             sock.recv(1)\n"
        );
        std::fs::write(&root_script_path, root_script).expect("Failed to write root script");

        let output_path_str = output_path.to_string_lossy().to_string();
        let control_path = temp_dir.path().join("control.fifo");
        let control_spec = format!("fifo:{}", control_path.display());
        let child = spawn_chronon_run_with_options(
            &["--subprocesses", "--control", &control_spec],
            &output_path_str,
            "30",
            &[&python, root_script_path.to_str().unwrap()],
        );
        let mut stream = accept_with_timeout(&listener).expect("Child parent did not connect");
        let child_pid = parse_ready_pid(&wait_for_signal(&mut stream, b"\n").unwrap());
        let subprocess_output = chronon_process::children::subprocess_output_path(
            &output_path_str,
            chronon_process::Pid::from_raw(child_pid),
        );
        let timeout = std::time::Duration::from_secs(30);
        let output = std::thread::scope(|scope| {
            let mut stream = stream;
            let output = scope.spawn(|| wait_for_controlled_exit_or_panic(child, timeout, context));
            let mut control = open_control_fifo(&control_path, "open subprocess control FIFO");
            wait_for_subprocess_sample(&mut control, temp_dir.path(), child_pid, context);
            stream.write_all(b"x").unwrap();
            wait_for_signal(&mut stream, b"exited").unwrap();
            common::wait_for_path(
                std::path::Path::new(&subprocess_output),
                common::CONTROL_WAIT_TIMEOUT,
                context,
            );
            control.write_all(b"stop\n").unwrap();
            drop(stream);
            output.join().unwrap()
        });

        assert_chronon_success(&output, context);
        assert_stderr_contains(
            &output,
            &format!("Attached subprocess {child_pid} (python)"),
            "stderr should show subprocess attach success before child exits",
        );
        assert_stderr_contains(
            &output,
            "Subprocess summary: 1 discovered, 1 attached, 0 exited before attach",
            "stderr should keep successfully attached subprocesses counted as attached",
        );
        assert_stderr_not_contains(
            &output,
            "already gone during shutdown",
            "stderr should not warn when an attached subprocess profiler already exited cleanly",
        );

        assert_svg_output(&subprocess_output);
        super::assert_file_contains(
            &subprocess_output,
            PROFILED_FUNC_NAME,
            "short-lived subprocess profile should contain Python child function",
        );
    }

    #[test]
    fn test_run_spawn_python_script() {
        // GIVEN
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let script_path = temp_dir.path().join("test_script.py");
        std::fs::write(&script_path, socket_ready_profiled_sleep_script(port, 30))
            .expect("Failed to write script");

        let temp_output = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_output.path().to_string_lossy().to_string();

        // WHEN
        let start = std::time::Instant::now();
        let child = spawn_chronon_run(&output_path, "2", &[&python, script_path.to_str().unwrap()]);
        let _stream = wait_for_ready_or_panic(
            &listener,
            "Python script did not connect",
            "Python script did not send ready",
        );

        let output = child
            .wait_with_output()
            .expect("Failed to wait for chronon");
        let elapsed = start.elapsed();

        // THEN
        assert_chronon_success(&output, "Spawn Python script");
        assert_profile_elapsed(&output, elapsed, "Spawn Python script");
        assert_svg_output(&output_path);
        assert_svg_has_python_frames(&output_path);
    }

    #[test]
    #[cfg(unix)]
    fn test_run_spawn_executable_python_script() {
        assert_spawn_executable_python_script_with_options(
            &[],
            "Spawn directly executable Python script",
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_run_spawn_executable_python_script_with_legacy_startup_method() {
        assert_spawn_executable_python_script_with_options(
            &["--startup-method", "trace-exec"],
            "Spawn directly executable Python script with legacy startup option",
        );
    }

    #[test]
    fn test_run_quiet_spawn_python_script() {
        assert_quiet_spawn_python_script("Spawn Python script with --quiet");
    }

    #[test]
    #[cfg(unix)]
    fn test_run_spawn_python_script_blocking() {
        assert_spawn_python_script_with_options(
            &["--blocking"],
            "Spawn Python script with blocking",
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_run_spawn_python_script_native() {
        assert_spawn_python_script_with_options(
            &["-f", "binary", "--native", "--startup-timeout", "10s"],
            "Spawn Python script with native",
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_run_spawn_python_script_blocking_native() {
        assert_spawn_python_script_with_options(
            &[
                "-f",
                "binary",
                "--blocking",
                "--native",
                "--startup-timeout",
                "10s",
            ],
            "Spawn Python script with blocking native",
        );
    }

    #[test]
    fn test_run_spawn_trampoline_exec_chain() {
        assert_spawn_trampoline_exec_chain_with_options(
            &[],
            "Spawn Python via trampoline exec chain",
        );
    }

    #[test]
    fn test_run_spawn_follows_forked_python_native_wrapper() {
        assert_spawn_forking_native_wrapper_with_options(
            &[],
            "Spawn Python through forking native wrapper",
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_run_spawn_follows_forked_python_native_wrapper_with_blocking_native() {
        assert_spawn_forking_native_wrapper_with_options(
            &[
                "-f",
                "binary",
                "--blocking",
                "--native",
                "--startup-timeout",
                "10s",
            ],
            "Spawn Python through forking native wrapper with blocking and native frames",
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_run_spawn_trampoline_exec_chain_native() {
        assert_spawn_trampoline_exec_chain_with_options(
            &["-f", "binary", "--native", "--startup-timeout", "10s"],
            "Spawn Python via native trampoline exec chain",
        );
    }

    #[test]
    fn test_run_subprocesses_tracks_shell_wrapper_exec_chain_within_grace() {
        assert_subprocess_wrapper_exec_chain_with_delay(
            "0.3",
            &["--subprocesses"],
            "Track shell wrapper subprocess that execs Python within grace window",
        );
    }

    #[test]
    fn test_run_subprocesses_follows_python_behind_waiting_shell() {
        assert_subprocess_followed_through_shell(
            false,
            "Track Python whose parent is a shell that never becomes Python",
        );
    }

    #[test]
    fn test_run_subprocesses_follows_python_orphaned_by_exited_shell() {
        assert_subprocess_followed_through_shell(
            true,
            "Track Python whose parent shell exited before a discovery poll",
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_run_subprocesses_waits_for_exec_of_spawned_child() {
        let python = common::python_path();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let output_path = temp_dir.path().join("profile.svg");
        let fifo_path = temp_dir.path().join("exec.fifo");
        let child_script_path = temp_dir.path().join("child_script.py");
        let root_script_path = temp_dir.path().join("root_script.py");
        write_script(
            &child_script_path,
            "import time\ndef profiled_sleep():\n    time.sleep(4)\nprofiled_sleep()\n",
        );
        // The child opens the FIFO before it calls exec, and waits there for the
        // shell to open the other end. Until then it runs on our memory.
        write_script(
            &root_script_path,
            &format!(
                r#"
import os, subprocess, sys

fifo = {fifo_path:?}
os.mkfifo(fifo)
subprocess.Popen(['sh', '-c', 'sleep 1; : > "$0"', fifo])
child = os.posix_spawn(
    sys.executable,
    [sys.executable, {child_script_path:?}],
    os.environ,
    file_actions=[(os.POSIX_SPAWN_OPEN, 0, fifo, os.O_RDONLY, 0)],
)
os.waitpid(child, 0)
"#
            ),
        );

        let output = run_chronon(&[
            "run",
            "--subprocesses",
            "--poll-interval",
            "50ms",
            "--startup-timeout",
            "10s",
            "-o",
            &output_path.to_string_lossy(),
            "--",
            &python,
            &root_script_path.to_string_lossy(),
        ]);

        assert_chronon_success(&output, "Subprocess that calls exec late");
        let profiles = std::fs::read_dir(temp_dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "svg"))
            .filter(|path| *path != output_path)
            .collect::<Vec<_>>();
        assert_eq!(profiles.len(), 1, "one Python child should be profiled");
        super::assert_file_contains(
            &profiles[0],
            PROFILED_FUNC_NAME,
            "subprocess profile should show the child, not its parent",
        );
    }

    #[test]
    fn test_run_quiet_subprocesses_suppress_info_and_summaries() {
        assert_subprocess_wrapper_exec_chain_with_delay(
            "0.3",
            &["--quiet", "--subprocesses"],
            "Quiet subprocess tracking should suppress info and summary lines",
        );
    }

    #[test]
    fn test_run_subprocesses_softens_transient_attach_miss() {
        assert_subprocess_exits_before_attach(
            &["--subprocesses"],
            "Subprocess that exits before attach should surface as a soft warning",
        );
    }

    #[test]
    fn test_run_quiet_subprocess_warning_still_visible() {
        assert_subprocess_exits_before_attach(
            &["--quiet", "--subprocesses"],
            "Quiet subprocess tracking should still surface attach-race warnings",
        );
    }

    #[test]
    fn test_run_subprocesses_does_not_warn_for_clean_child_shutdown() {
        assert_subprocess_clean_exit_before_shutdown(
            "Short-lived attached subprocess should not look like a shutdown failure",
        );
    }

    #[test]
    fn test_run_spawn_finalizes_if_target_execs_after_init() {
        let marker_dir = TempDir::new().expect("marker directory");
        let marker = marker_dir.path().join("replacement-completed");
        let release = marker_dir.path().join("release-replacement");
        let (sleeper, _temp_dir) = build_native_program(
            "sleeper.c",
            "#include <stdio.h>\n#include <unistd.h>\nint main(int argc, char **argv) { for (int i = 0; i < 1500 && access(argv[1], F_OK); i++) usleep(10000); if (access(argv[1], F_OK)) return 2; FILE *f = fopen(argv[2], \"w\"); if (!f) return 1; fclose(f); return 0; }\n",
        );
        let sleeper = escape_single_quoted_literal(&sleeper.to_string_lossy());
        let release_arg = escape_single_quoted_literal(&release.to_string_lossy());
        let marker_arg = escape_single_quoted_literal(&marker.to_string_lossy());
        let setup = EXEC_REPLACEMENT_SETUP;

        assert_post_init_exec_finalizes_profile(
            |port| {
                format!(
                    "import os,socket; \
                     s=socket.socket(); s.connect(('127.0.0.1',{port})); s.sendall(b'ready\\n'); \
                     assert s.recv(1) == b'x'; \
                     {setup} os.execv('{sleeper}', ['{sleeper}', '{release_arg}', '{marker_arg}'])"
                )
            },
            "Python process did not connect",
            "Python process did not send ready",
        );
        std::fs::write(&release, b"").expect("release replacement executable");
        common::wait_for_path(
            &marker,
            std::time::Duration::from_secs(5),
            "replacement executable was stopped after exec",
        );
    }

    #[test]
    fn test_run_spawn_finalizes_if_target_reexecs_same_executable_after_init() {
        let marker_dir = TempDir::new().expect("marker directory");
        let marker = marker_dir.path().join("replacement-completed");
        let release = marker_dir.path().join("release-replacement");
        let replacement_script = marker_dir.path().join("replacement.py");
        let release_arg = escape_single_quoted_literal(&release.to_string_lossy());
        let marker_arg = escape_single_quoted_literal(&marker.to_string_lossy());
        std::fs::write(
            &replacement_script,
            format!(
                "import pathlib, time\nrelease = pathlib.Path('{release_arg}')\nfor _ in range(1500):\n    if release.exists():\n        pathlib.Path('{marker_arg}').touch()\n        break\n    time.sleep(0.01)\n"
            ),
        )
        .expect("write replacement Python script");
        let script_arg = escape_single_quoted_literal(&replacement_script.to_string_lossy());
        let python = common::python_path();
        let python_escaped = escape_single_quoted_literal(&python);
        let setup = EXEC_REPLACEMENT_SETUP;

        assert_post_init_exec_finalizes_profile(
            |port| {
                format!(
                    "import os,socket; \
                     s=socket.socket(); s.connect(('127.0.0.1',{port})); s.sendall(b'ready\\n'); \
                     assert s.recv(1) == b'x'; \
                     {setup} os.execv('{python_escaped}', ['{python_escaped}', '{script_arg}'])"
                )
            },
            "Python process did not connect",
            "Python process did not send ready",
        );
        std::fs::write(&release, b"").expect("release replacement Python");
        common::wait_for_path(
            &marker,
            std::time::Duration::from_secs(5),
            "replacement Python did not run after exec",
        );
    }
}

//! CLI Integration Tests for chronon
//!
//! These tests verify the CLI commands (`run`, `dump`, `benchmark`) work correctly
//! with real Python processes. Uses socket-based synchronization.
//!
//! ## Running Tests
//!
//! ```bash
//! cargo build
//! CHRONON_TEST_PYTHON=/path/to/python3.13+ cargo test --test test_cli
//! ```

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use tempfile::{NamedTempFile, TempDir};

use common::{
    accept_with_timeout, chronon_binary_path, create_server_socket_ephemeral,
    setup_python_with_socket, socket_ready_script, wait_for_signal, PythonFixture,
};

/// Read a file and parse it as JSON.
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

/// Run the chronon binary with the given arguments.
fn run_chronon(args: &[&str]) -> Output {
    Command::new(chronon_binary_path())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to execute chronon")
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
        &combined[..combined.len().min(500)]
    );
}

fn assert_svg_output(path: &str) {
    let content = std::fs::read_to_string(path).expect("Failed to read output file");
    assert!(
        content.contains("<svg"),
        "Output should be SVG flamegraph, got: {}",
        &content[..content.len().min(200)]
    );
}

fn assert_svg_has_python_frames(path: &str) {
    let content = std::fs::read_to_string(path).expect("Failed to read output file");
    assert!(
        content.contains("&lt;module&gt;"),
        "Expected Python frames in SVG output. Preview: {}",
        &content[..content.len().min(500)]
    );
}

/// Compile a minimal C program from source and return its path plus a guard
/// that keeps the temp dir alive.
fn build_native_program(source_name: &str, source: &str) -> (PathBuf, TempDir) {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let src = temp_dir.path().join(source_name);
    let bin = temp_dir.path().join("program");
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
            &content[..content.len().min(500)]
        );
        assert!(
            content.contains("opcode:"),
            "Output should contain synthetic opcode frames.\nContent preview: {}",
            &content[..content.len().min(500)]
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
        let json = read_json_file(&output_path);
        let events = json
            .get("traceEvents")
            .and_then(|v| v.as_array())
            .expect("Chrometrace JSON should have traceEvents array");
        assert!(!events.is_empty(), "Chrometrace should have events");
        assert!(
            events.iter().any(|e| e["ph"].as_str() == Some("B")),
            "Chrometrace should include begin slice events"
        );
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
        assert_chronon_success(&replay_output, "Replay to chrometrace");

        let json = read_json_file(&trace_path);
        let events = json
            .get("traceEvents")
            .and_then(|v| v.as_array())
            .expect("Chrometrace replay JSON should have traceEvents array");
        assert!(!events.is_empty(), "Chrometrace replay should have events");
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
            &content[..content.len().min(500)]
        );
        assert!(
            content.contains("opcode:"),
            "Replay output should contain synthetic opcode frames.\nContent preview: {}",
            &content[..content.len().min(500)]
        );
    }
}

mod run_error_cases {
    use super::*;

    #[test]
    fn test_run_invalid_pid() {
        let output = run_chronon(&["run", "-p", "999999999", "-d", "1"]);
        assert!(!output.status.success(), "Should fail for invalid PID");
    }

    #[test]
    #[cfg(all(feature = "native", target_os = "linux"))]
    fn test_run_non_python_pid_falls_back_to_native() {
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

        assert_chronon_success(&output, "Native fallback for non-Python process");
        assert_output_contains_any(
            &output,
            &["native", "not a python", "falling back"],
            "Should warn about native fallback",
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
    #[cfg(feature = "native")]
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
        let output = run_chronon(&[
            "run",
            "--format",
            "gecko",
            "--mode",
            "cpu",
            "--",
            "python3",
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
}

mod dump_command {
    use super::*;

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
                &combined[..combined.len().min(1000)]
            );
        }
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
        assert!(
            out_without.len() < out_with.len(),
            "--no-source output ({} bytes) should be shorter than with-source output ({} bytes)",
            out_without.len(),
            out_with.len()
        );
    }

    #[test]
    fn test_dump_locals_flag() {
        // GIVEN
        let (listener, port) = create_server_socket_ephemeral();
        let script = format!(
            r"
import socket, time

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
            &combined[..combined.len().min(1200)]
        );
        assert!(
            combined.contains("Locals:"),
            "Dump --locals output should contain Locals section.\nGot: {}",
            &combined[..combined.len().min(1200)]
        );
        assert!(
            combined.contains("arg1"),
            "Dump --locals output should include argument names.\nGot: {}",
            &combined[..combined.len().min(1200)]
        );
        assert!(
            combined.contains("local_value"),
            "Dump --locals output should include local variable names.\nGot: {}",
            &combined[..combined.len().min(1200)]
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
            &combined[..combined.len().min(1000)]
        );
    }

    #[test]
    fn test_dump_invalid_pid() {
        let output = run_chronon(&["dump", "-p", "999999999"]);
        assert!(!output.status.success(), "Dump should fail for invalid PID");
    }

    #[test]
    #[cfg(all(feature = "native", target_os = "linux"))]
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

        assert!(
            combined.contains("Falling back to native-only dump"),
            "Dump should warn about native-only fallback.\nGot: {combined}"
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

mod benchmark_command {
    use super::*;

    #[test]
    fn test_benchmark_basic_output() {
        let (fixture, _stream) = setup_python_with_socket(30);

        let output = run_chronon(&["benchmark", &fixture.pid().to_string(), "-d", "1"]);

        assert_chronon_success(&output, "Benchmark");
        assert_output_contains_any(
            &output,
            &["benchmark", "sample", "rate", "/s"],
            "Benchmark results",
        );
    }

    #[test]
    fn test_benchmark_threads_all() {
        let (fixture, _stream) = setup_python_with_socket(30);
        let output = run_chronon(&[
            "benchmark",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "--threads",
            "all",
        ]);
        assert_chronon_success(&output, "Benchmark --threads all");
        assert_output_contains_any(
            &output,
            &["sample", "/s"],
            "Benchmark should report sampling rate",
        );
    }

    #[test]
    fn test_benchmark_threads_main() {
        let (fixture, _stream) = setup_python_with_socket(30);
        let output = run_chronon(&[
            "benchmark",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "--threads",
            "main",
        ]);
        assert_chronon_success(&output, "Benchmark --threads main");
        assert_output_contains_any(
            &output,
            &["sample", "/s"],
            "Benchmark should report sampling rate",
        );
    }

    #[test]
    fn test_benchmark_no_cache() {
        let (fixture, _stream) = setup_python_with_socket(30);
        let output = run_chronon(&[
            "benchmark",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "--no-cache",
        ]);
        assert_chronon_success(&output, "Benchmark --no-cache");
        assert_output_contains_any(
            &output,
            &["sample", "/s"],
            "Benchmark should report sampling rate",
        );
    }

    #[test]
    fn test_benchmark_show_stats() {
        let (fixture, _stream) = setup_python_with_socket(30);
        let output = run_chronon(&[
            "benchmark",
            &fixture.pid().to_string(),
            "-d",
            "1",
            "--show-stats",
        ]);
        assert_chronon_success(&output, "Benchmark --show-stats");
        assert_output_contains_any(
            &output,
            &["sample", "/s"],
            "Benchmark should report sampling rate",
        );
        assert_output_contains_any(
            &output,
            &[
                "unwinder statistics",
                "sample error statistics",
                "frame cache",
            ],
            "show-stats should display unwinder/error statistics sections",
        );
    }

    #[test]
    fn test_benchmark_invalid_pid() {
        let output = run_chronon(&["benchmark", "999999999", "-d", "1"]);
        assert!(
            !output.status.success(),
            "Benchmark should fail for invalid PID"
        );
    }
}

mod run_spawn_process {
    use super::*;
    use std::process::Child;
    use std::thread::JoinHandle;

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

    fn spawn_chronon_run(
        output_path: &str,
        duration_secs: &str,
        command: &[&str],
    ) -> SpawnedChronon {
        let mut args = vec!["run", "-o", output_path, "-d", duration_secs, "--"];
        args.extend_from_slice(command);

        let mut cmd = Command::new(chronon_binary_path());
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());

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

    fn wait_for_ready_or_panic(
        listener: &TcpListener,
        connect_context: &str,
        ready_context: &str,
    ) -> TcpStream {
        let mut stream = accept_with_timeout(listener).expect(connect_context);
        wait_for_signal(&mut stream, b"ready").expect(ready_context);
        stream
    }

    fn assert_post_init_exec_failure(
        build_inline_code: impl FnOnce(u16) -> String,
        connect_context: &str,
        ready_context: &str,
    ) {
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_output = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_output.path().to_string_lossy().to_string();
        let inline_code = build_inline_code(port);

        let child = spawn_chronon_run(&output_path, "30", &[&python, "-c", &inline_code]);
        let mut stream = wait_for_ready_or_panic(&listener, connect_context, ready_context);
        stream
            .write_all(b"x")
            .expect("Failed to signal python exec transition");

        let output = child
            .wait_with_output()
            .expect("Failed to wait for chronon");

        assert!(
            !output.status.success(),
            "Run should fail when target execs after initialization.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_output_contains_any(
            &output,
            &["changed process image during profiling", "exec transition"],
            "stderr should explain exec transition failure",
        );
    }

    #[test]
    fn test_run_spawn_python_script() {
        // GIVEN
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let script_path = temp_dir.path().join("test_script.py");
        std::fs::write(&script_path, socket_ready_script(port, 30))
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
        assert!(
            elapsed >= std::time::Duration::from_millis(1500),
            "spawned profiling should run close to the requested duration; elapsed={elapsed:?}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_svg_output(&output_path);
    }

    #[test]
    fn test_run_spawn_python_inline_code() {
        // GIVEN
        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_output = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_output.path().to_string_lossy().to_string();

        let inline_code = format!(
            "import socket,time; s=socket.socket(); \
             s.connect(('localhost',{port})); s.sendall(b'ready\\n'); \
             time.sleep(30)"
        );

        // WHEN
        let child = spawn_chronon_run(&output_path, "2", &[&python, "-c", &inline_code]);
        let _stream = wait_for_ready_or_panic(
            &listener,
            "Python -c did not connect",
            "Python -c did not send ready",
        );

        let output = child
            .wait_with_output()
            .expect("Failed to wait for chronon");

        // THEN
        assert_chronon_success(&output, "Spawn Python with -c");
        assert_svg_output(&output_path);
    }

    #[test]
    fn test_run_spawn_trampoline_exec_chain() {
        // GIVEN
        let Some(shell) = require_executable("sh", "trampoline test") else {
            return;
        };
        let Some(env_bin) = require_executable("env", "trampoline test") else {
            return;
        };

        let python = common::python_path();
        let (listener, port) = create_server_socket_ephemeral();
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let step1_path = temp_dir.path().join("step1.sh");
        let step2_path = temp_dir.path().join("step2.sh");

        let step1 = format!(
            "#!/bin/sh\n\
             exec \"{}\" \"{}\" \"$@\"\n",
            shell.display(),
            step2_path.display()
        );
        write_script(&step1_path, &step1);

        let step2 = format!(
            "#!/bin/sh\n\
             PYTHON_BIN=\"$1\"\n\
             exec \"{}\" \"$PYTHON_BIN\" -c \"import socket,time; s=socket.socket(); s.connect(('127.0.0.1',{port})); s.sendall(b'ready\\n'); time.sleep(30)\"\n",
            env_bin.display(),
        );
        write_script(&step2_path, &step2);

        let temp_output = NamedTempFile::new().expect("Failed to create temp file");
        let output_path = temp_output.path().to_string_lossy().to_string();

        // WHEN
        let child = spawn_chronon_run(
            &output_path,
            "2",
            &[
                shell.to_str().unwrap(),
                step1_path.to_str().unwrap(),
                &python,
            ],
        );
        let _stream = wait_for_ready_or_panic(
            &listener,
            "Trampoline Python process did not connect",
            "Trampoline Python process did not send ready",
        );

        let output = child
            .wait_with_output()
            .expect("Failed to wait for chronon");

        // THEN
        assert_chronon_success(&output, "Spawn Python via trampoline exec chain");
        assert_svg_output(&output_path);
        assert_svg_has_python_frames(&output_path);
    }

    #[test]
    fn test_run_spawn_fails_if_target_execs_after_init() {
        let Some(shell) = require_executable("sh", "exec-after-init test") else {
            return;
        };

        let shell_escaped = shell
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('\'', "\\'");

        assert_post_init_exec_failure(
            |port| {
                format!(
                    "import os,socket; \
                     s=socket.socket(); s.connect(('127.0.0.1',{port})); s.sendall(b'ready\\n'); \
                     s.recv(1); \
                     os.execv('{shell_escaped}', ['sh', '-c', 'sleep 30'])"
                )
            },
            "Python process did not connect",
            "Python process did not send ready",
        );
    }
}

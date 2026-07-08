#![cfg(unix)]

mod common;

use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use scopeguard::guard;
use tempfile::TempDir;

use nix::sys::socket::{setsockopt, sockopt};

use chronon_formats::collectors::binary_format::header::{FOOTER_SIZE, HEADER_SIZE};
use chronon_formats::collectors::binary_format::{MAGIC, VERSION};
use chronon_formats::output::snapshot_filename;

use common::{
    chronon_binary_path, connect_unix_with_retry, read_line_with_timeout, setup_python_with_socket,
    ChildWaitTimeout, CONTROL_POLL_INTERVAL, CONTROL_WAIT_TIMEOUT,
};

fn spawn_chronon_with_control(
    pid: i32,
    format: &str,
    output: &Path,
    control_spec: &str,
) -> std::process::Child {
    Command::new(chronon_binary_path())
        .args([
            "run",
            "-p",
            &pid.to_string(),
            "-f",
            format,
            "-o",
            output.to_str().expect("utf8 output path"),
            "-d",
            "30",
            "--control",
            control_spec,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn chronon")
}

#[test]
fn test_control_fifo_stop_ends_run_early() {
    let (fixture, _stream) = setup_python_with_socket(30);
    let temp = TempDir::new().expect("temp dir");
    let output = temp.path().join("profile.folded");
    let control = temp.path().join("chronon.ctl");

    let mut chronon = guard(
        spawn_chronon_with_control(
            fixture.pid(),
            "stackcollapse",
            &output,
            &format!("fifo:{}", control.display()),
        ),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );

    common::wait_for_path(&control, CONTROL_WAIT_TIMEOUT, "control path");

    let mut fifo = std::fs::OpenOptions::new()
        .write(true)
        .open(&control)
        .expect("open fifo");
    let snapshot_path = PathBuf::from(snapshot_filename(
        output.to_str().expect("utf8 output path"),
        1,
    ));
    let snapshot_start = Instant::now();
    while !snapshot_path.exists() {
        fifo.write_all(b"snapshot\n").expect("write snapshot");
        fifo.flush().expect("flush snapshot");
        assert!(
            snapshot_start.elapsed() < CONTROL_WAIT_TIMEOUT,
            "timed out waiting for FIFO snapshot output {}",
            snapshot_path.display()
        );
        std::thread::sleep(CONTROL_POLL_INTERVAL);
    }
    validate_format("stackcollapse", &snapshot_path);

    fifo.write_all(b"stop\n").expect("write stop");
    fifo.flush().expect("flush stop");

    let status = chronon
        .wait_timeout(CONTROL_WAIT_TIMEOUT)
        .expect("wait timeout check")
        .expect("chronon did not exit after stop");
    assert!(status.success(), "chronon failed with status {status}");
    assert!(output.exists(), "expected output file {}", output.display());
    validate_format("stackcollapse", &output);
}

#[test]
fn test_control_disable_still_exits_when_target_dies() {
    let (mut fixture, _stream) = setup_python_with_socket(30);
    let temp = TempDir::new().expect("temp dir");
    let output = temp.path().join("profile.folded");
    let control = temp.path().join("chronon.sock");

    let mut chronon = guard(
        spawn_chronon_with_control(
            fixture.pid(),
            "stackcollapse",
            &output,
            &format!("unix:{}", control.display()),
        ),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );

    let mut stream = connect_unix_with_retry(&control, CONTROL_WAIT_TIMEOUT, "control path");
    stream
        .set_read_timeout(Some(CONTROL_POLL_INTERVAL))
        .expect("set read timeout");
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    stream.write_all(b"disable\n").expect("write disable");
    stream.flush().expect("flush disable");

    let mut disable_reply = String::new();
    read_line_with_timeout(
        &mut reader,
        &mut disable_reply,
        CONTROL_WAIT_TIMEOUT,
        "[control disable] reply",
    );
    assert_eq!(disable_reply, "ok disable\n");

    fixture.kill().expect("kill target");

    let status = chronon
        .wait_timeout(CONTROL_WAIT_TIMEOUT)
        .expect("wait timeout check")
        .expect("chronon did not exit after target died while paused");
    assert!(
        status.success(),
        "chronon failed after paused target exit with status {status}"
    );
}

#[test]
fn test_control_reply_disconnect_does_not_abort_profiling() {
    let (mut fixture, _stream) = setup_python_with_socket(30);
    let temp = TempDir::new().expect("temp dir");
    let output = temp.path().join("profile.bin");
    let control = temp.path().join("chronon.sock");

    let mut chronon = guard(
        spawn_chronon_with_control(
            fixture.pid(),
            "binary",
            &output,
            &format!("unix:{}", control.display()),
        ),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );

    let mut stream = connect_unix_with_retry(&control, CONTROL_WAIT_TIMEOUT, "control path");
    stream.write_all(b"disable\n").expect("write disable");
    stream.flush().expect("flush disable");
    let linger = nix::libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    setsockopt(&stream, sockopt::Linger, &linger).expect("set SO_LINGER");
    drop(stream);

    let mut survivor = connect_unix_with_retry(&control, CONTROL_WAIT_TIMEOUT, "control path");
    survivor
        .set_read_timeout(Some(CONTROL_POLL_INTERVAL))
        .expect("set read timeout");
    let mut survivor_reader = BufReader::new(survivor.try_clone().expect("clone stream"));
    survivor.write_all(b"enable\n").expect("write enable");
    survivor.flush().expect("flush enable");
    let mut enable_reply = String::new();
    read_line_with_timeout(
        &mut survivor_reader,
        &mut enable_reply,
        CONTROL_WAIT_TIMEOUT,
        "[control enable after disconnect] reply",
    );
    assert_eq!(enable_reply, "ok enable\n");
    assert!(
        chronon.try_wait().expect("check chronon status").is_none(),
        "chronon exited after the control client disconnected"
    );

    fixture.kill().expect("kill target");
    let status = chronon
        .wait_timeout(CONTROL_WAIT_TIMEOUT)
        .expect("wait timeout check")
        .expect("chronon did not exit after target died");
    assert!(status.success(), "chronon failed with status {status}");
}

/// Read a file as text, panicking with a format-tagged message on failure.
fn read_text(format: &str, path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("[{format}] read output: {e}"))
}

/// Read and parse a JSON file, panicking with a format-tagged message on failure.
fn read_json(format: &str, path: &Path) -> serde_json::Value {
    let content = read_text(format, path);
    serde_json::from_str(&content).unwrap_or_else(|e| panic!("[{format}] invalid JSON: {e}"))
}

/// Validate that an output file contains well-formed data for the given format.
fn validate_format(format: &str, path: &Path) {
    match format {
        "stackcollapse" => {
            let content = read_text(format, path);
            assert!(!content.is_empty(), "[{format}] output is empty");
            for line in content.lines() {
                let last_space = line.rfind(' ');
                assert!(
                    last_space.is_some(),
                    "[{format}] line missing space-separated count: {line:?}"
                );
                let count_str = &line[last_space.unwrap() + 1..];
                assert!(
                    count_str.parse::<u64>().is_ok(),
                    "[{format}] invalid sample count {count_str:?} in line: {line:?}"
                );
            }
        }
        "flamegraph" => {
            let content = read_text(format, path);
            assert!(
                content.contains("<svg"),
                "[{format}] output is not valid SVG (missing <svg tag)"
            );
        }
        "gecko" => {
            let json = read_json(format, path);
            assert!(json.get("meta").is_some(), "[{format}] missing 'meta' key");
            assert!(
                json.get("threads").is_some(),
                "[{format}] missing 'threads' key"
            );
        }
        "speedscope" => {
            let json = read_json(format, path);
            assert!(
                json.get("$schema")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.contains("speedscope")),
                "[{format}] missing or wrong '$schema' key"
            );
            assert!(
                json.get("profiles").is_some(),
                "[{format}] missing 'profiles' key"
            );
            assert!(
                json.get("shared").is_some(),
                "[{format}] missing 'shared' key"
            );
        }
        "chrometrace" => {
            let json = read_json(format, path);
            assert!(
                json.get("traceEvents").and_then(|v| v.as_array()).is_some(),
                "[{format}] missing or invalid 'traceEvents' array"
            );
        }
        "binary" => {
            let bytes =
                std::fs::read(path).unwrap_or_else(|e| panic!("[{format}] read output: {e}"));
            let min_size = HEADER_SIZE + FOOTER_SIZE;
            assert!(
                bytes.len() >= min_size,
                "[{format}] binary file too small ({} bytes, need >= {min_size})",
                bytes.len()
            );
            let magic = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            assert_eq!(magic, MAGIC, "[{format}] bad binary magic");
            let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
            assert_eq!(
                version, VERSION,
                "[{format}] unexpected binary version {version}"
            );
        }
        _ => panic!("unknown format: {format}"),
    }
}

/// Shared snapshot-and-stop test logic for any output format.
///
/// Spawns chronon with a unix control socket and the given format,
/// issues a snapshot command, validates the response and output file
/// contents, then issues stop and verifies clean exit. Both the
/// snapshot and the final output are validated for format correctness.
fn run_snapshot_test(format: &str, output_filename: &str) {
    let (fixture, _stream) = setup_python_with_socket(30);
    let temp = TempDir::new().expect("temp dir");
    let output = temp.path().join(output_filename);
    let control = temp.path().join("chronon.sock");

    let mut chronon = guard(
        spawn_chronon_with_control(
            fixture.pid(),
            format,
            &output,
            &format!("unix:{}", control.display()),
        ),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );

    let mut stream = connect_unix_with_retry(&control, CONTROL_WAIT_TIMEOUT, "control path");
    stream
        .set_read_timeout(Some(CONTROL_POLL_INTERVAL))
        .expect("set read timeout");
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    // Retry snapshot until samples are collected (avoids race on CI).
    let mut snapshot_reply = String::new();
    let snapshot_start = Instant::now();
    loop {
        stream.write_all(b"snapshot\n").expect("write snapshot");
        stream.flush().expect("flush snapshot");

        let remaining = CONTROL_WAIT_TIMEOUT.saturating_sub(snapshot_start.elapsed());
        read_line_with_timeout(
            &mut reader,
            &mut snapshot_reply,
            remaining,
            &format!("[{format}] snapshot reply"),
        );

        if snapshot_reply.starts_with("ok snapshot ") {
            break;
        }
        assert!(
            snapshot_reply.starts_with("err snapshot "),
            "[{format}] unexpected snapshot reply: {snapshot_reply:?}"
        );
        assert!(
            snapshot_start.elapsed() < CONTROL_WAIT_TIMEOUT,
            "[{format}] timed out waiting for samples before snapshot"
        );
        std::thread::sleep(CONTROL_POLL_INTERVAL);
    }
    let snapshot_path = PathBuf::from(
        snapshot_reply
            .trim_end()
            .strip_prefix("ok snapshot ")
            .expect("snapshot prefix"),
    );
    assert!(
        snapshot_path.is_absolute(),
        "[{format}] snapshot path is not absolute: {}",
        snapshot_path.display()
    );
    let canonical = std::fs::canonicalize(&snapshot_path).expect("canonicalize snapshot path");
    assert_eq!(
        snapshot_path,
        canonical,
        "[{format}] snapshot path is not canonical: {}",
        snapshot_path.display()
    );
    validate_format(format, &snapshot_path);

    // -- stop --
    stream.write_all(b"stop\n").expect("write stop");
    stream.flush().expect("flush stop");

    let mut stop_reply = String::new();
    read_line_with_timeout(
        &mut reader,
        &mut stop_reply,
        CONTROL_WAIT_TIMEOUT,
        &format!("[{format}] stop reply"),
    );
    assert_eq!(stop_reply, "ok stop\n");

    let status = chronon
        .wait_timeout(CONTROL_WAIT_TIMEOUT)
        .expect("wait timeout check")
        .expect("chronon did not exit after stop");
    assert!(
        status.success(),
        "[{format}] chronon failed with status {status}"
    );
    validate_format(format, &output);
}

#[test]
fn test_control_snapshot_stackcollapse() {
    run_snapshot_test("stackcollapse", "profile.folded");
}

#[test]
fn test_control_snapshot_flamegraph() {
    run_snapshot_test("flamegraph", "profile.svg");
}

#[test]
fn test_control_snapshot_gecko() {
    run_snapshot_test("gecko", "profile.gecko.json");
}

#[test]
fn test_control_snapshot_speedscope() {
    run_snapshot_test("speedscope", "profile.speedscope.json");
}

#[test]
fn test_control_snapshot_chrometrace() {
    run_snapshot_test("chrometrace", "profile.chrometrace.json");
}

#[test]
fn test_control_snapshot_binary() {
    run_snapshot_test("binary", "profile.bin");
}

/// A control-channel `snapshot` under `--subprocesses --merge` must assemble a
/// sequenced merged profile (via the live-snapshot directory) rather than the
/// old rejection. Exercises snapshot_merge -> try_merge_bundle_dir end to end.
#[test]
fn test_control_snapshot_merge_speedscope() {
    let (fixture, _stream) = setup_python_with_socket(30);
    let temp = TempDir::new().expect("temp dir");
    let output = temp.path().join("profile.speedscope.json");
    let control = temp.path().join("chronon.sock");

    let mut chronon = guard(
        Command::new(chronon_binary_path())
            .args([
                "run",
                "-p",
                &fixture.pid().to_string(),
                "-f",
                "speedscope",
                "-o",
                output.to_str().expect("utf8 output path"),
                "-d",
                "30",
                "--subprocesses",
                "--merge",
                "--control",
                &format!("unix:{}", control.display()),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn chronon"),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );

    let mut stream = connect_unix_with_retry(&control, CONTROL_WAIT_TIMEOUT, "control path");
    stream
        .set_read_timeout(Some(CONTROL_POLL_INTERVAL))
        .expect("set read timeout");
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    // Retry until the merge root has gathered samples to merge.
    let mut snapshot_reply = String::new();
    let snapshot_start = Instant::now();
    loop {
        stream.write_all(b"snapshot\n").expect("write snapshot");
        stream.flush().expect("flush snapshot");

        let remaining = CONTROL_WAIT_TIMEOUT.saturating_sub(snapshot_start.elapsed());
        read_line_with_timeout(
            &mut reader,
            &mut snapshot_reply,
            remaining,
            "[merge] snapshot reply",
        );

        if snapshot_reply.starts_with("ok snapshot ") {
            break;
        }
        assert!(
            snapshot_reply.starts_with("err snapshot "),
            "[merge] unexpected snapshot reply: {snapshot_reply:?}"
        );
        assert!(
            snapshot_start.elapsed() < CONTROL_WAIT_TIMEOUT,
            "[merge] timed out waiting for samples before snapshot"
        );
        std::thread::sleep(CONTROL_POLL_INTERVAL);
    }

    // Reply detail is "<merged path>[ +N subprocess][ (incomplete: ...)]"; the
    // merged path is the first whitespace-delimited token.
    let detail = snapshot_reply
        .trim_end()
        .strip_prefix("ok snapshot ")
        .expect("snapshot prefix");
    let merged_path = PathBuf::from(detail.split(' ').next().expect("merged path token"));
    assert!(
        merged_path.exists(),
        "[merge] merged snapshot file missing: {}",
        merged_path.display()
    );
    let filename = merged_path
        .file_name()
        .expect("merged filename")
        .to_string_lossy();
    assert!(
        filename.contains(".001."),
        "[merge] merged snapshot lacks sequence number: {filename}"
    );
    validate_format("speedscope", &merged_path);

    stream.write_all(b"stop\n").expect("write stop");
    stream.flush().expect("flush stop");
    let mut stop_reply = String::new();
    read_line_with_timeout(
        &mut reader,
        &mut stop_reply,
        CONTROL_WAIT_TIMEOUT,
        "[merge] stop reply",
    );
    assert_eq!(stop_reply, "ok stop\n");

    let status = chronon
        .wait_timeout(CONTROL_WAIT_TIMEOUT)
        .expect("wait timeout check")
        .expect("chronon did not exit after stop");
    assert!(
        status.success(),
        "[merge] chronon failed with status {status}"
    );
}

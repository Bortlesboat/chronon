#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use scopeguard::guard;
use tempfile::TempDir;

use common::{chronon_binary_path, setup_python_with_socket};

const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

fn spawn_chronon_with_control(pid: i32, output: &Path, control_spec: &str) -> std::process::Child {
    Command::new(chronon_binary_path())
        .args([
            "run",
            "-p",
            &pid.to_string(),
            "-f",
            "stackcollapse",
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

fn wait_for_path(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < WAIT_TIMEOUT,
            "Timed out waiting for path: {}",
            path.display()
        );
        std::thread::sleep(POLL_INTERVAL);
    }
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
            &output,
            &format!("fifo:{}", control.display()),
        ),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );

    wait_for_path(&control);

    let mut fifo = std::fs::OpenOptions::new()
        .write(true)
        .open(&control)
        .expect("open fifo");
    fifo.write_all(b"stop\n").expect("write stop");
    fifo.flush().expect("flush stop");

    let status = chronon
        .wait_timeout(WAIT_TIMEOUT)
        .expect("wait timeout check")
        .expect("chronon did not exit after stop");
    assert!(status.success(), "chronon failed with status {status}");
    assert!(output.exists(), "expected output file {}", output.display());
}

#[test]
fn test_control_unix_snapshot_and_stop_responses() {
    let (fixture, _stream) = setup_python_with_socket(30);
    let temp = TempDir::new().expect("temp dir");
    let output = temp.path().join("profile.folded");
    let control = temp.path().join("chronon.sock");

    let mut chronon = guard(
        spawn_chronon_with_control(
            fixture.pid(),
            &output,
            &format!("unix:{}", control.display()),
        ),
        |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        },
    );

    wait_for_path(&control);

    let mut stream = UnixStream::connect(&control).expect("connect unix control");
    stream
        .set_read_timeout(Some(WAIT_TIMEOUT))
        .expect("set read timeout");
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    // Retry snapshot until samples are collected (avoids race on CI).
    let mut snapshot_reply = String::new();
    let snapshot_start = Instant::now();
    loop {
        stream.write_all(b"snapshot\n").expect("write snapshot");
        stream.flush().expect("flush snapshot");

        snapshot_reply.clear();
        reader
            .read_line(&mut snapshot_reply)
            .expect("read snapshot reply");

        if snapshot_reply.starts_with("ok snapshot ") {
            break;
        }
        assert!(
            snapshot_reply.starts_with("err snapshot "),
            "unexpected snapshot reply: {snapshot_reply:?}"
        );
        assert!(
            snapshot_start.elapsed() < WAIT_TIMEOUT,
            "timed out waiting for samples before snapshot"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
    let snapshot_path = PathBuf::from(
        snapshot_reply
            .trim_end()
            .strip_prefix("ok snapshot ")
            .expect("snapshot prefix"),
    );
    assert!(
        snapshot_path.is_absolute(),
        "snapshot path is not absolute: {}",
        snapshot_path.display()
    );
    let canonical_snapshot_path =
        std::fs::canonicalize(&snapshot_path).expect("canonicalize snapshot path");
    assert_eq!(
        snapshot_path,
        canonical_snapshot_path,
        "snapshot path is not canonical: {}",
        snapshot_path.display()
    );
    assert!(
        snapshot_path.exists(),
        "snapshot output does not exist: {}",
        snapshot_path.display()
    );

    stream.write_all(b"stop\n").expect("write stop");
    stream.flush().expect("flush stop");

    let mut stop_reply = String::new();
    reader.read_line(&mut stop_reply).expect("read stop reply");
    assert_eq!(stop_reply, "ok stop\n");

    let status = chronon
        .wait_timeout(WAIT_TIMEOUT)
        .expect("wait timeout check")
        .expect("chronon did not exit after stop");
    assert!(status.success(), "chronon failed with status {status}");
    assert!(output.exists(), "expected output file {}", output.display());
}

trait ChildWaitTimeout {
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>>;
}

impl ChildWaitTimeout for std::process::Child {
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let start = Instant::now();
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if start.elapsed() >= timeout {
                return Ok(None);
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

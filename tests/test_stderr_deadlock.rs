//! Regression test for profiling a parent that owns Chronon's stderr pipe.

#![cfg(target_os = "linux")]

#[allow(dead_code)]
mod common;

use std::process::{Command, Stdio};
use std::time::Duration;

use common::{chronon_binary_path, python_path, ChildWaitTimeout};

#[test]
fn parent_owned_stderr_pipe_does_not_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile.json");
    let script = r#"
import fcntl, json, os, signal, subprocess, sys, time
chronon, output = sys.argv[1:]
control = output + ".ctl"
stem, suffix = os.path.splitext(output)
snapshot = f"{stem}.001{suffix}"
r, w = os.pipe()
capacity = fcntl.fcntl(w, fcntl.F_SETPIPE_SZ, 4096)

# Opening the control FIFO for writing blocks until Chronon creates its reader.
# That happens after Chronon has replaced its inherited stderr endpoint, so the
# filler can then fill the pipe without relying on a scheduling delay.
filler = os.fork()
if filler == 0:
    os.close(r)
    while True:
        try:
            control_fd = os.open(control, os.O_WRONLY)
            break
        except FileNotFoundError:
            pass

    deadline = time.monotonic() + 5
    while not os.path.exists(snapshot):
        os.write(control_fd, b"snapshot\n")
        if time.monotonic() >= deadline:
            os.write(control_fd, b"stop\n")
            os._exit(2)
        time.sleep(0.01)

    flags = fcntl.fcntl(w, fcntl.F_GETFL)
    fcntl.fcntl(w, fcntl.F_SETFL, flags | os.O_NONBLOCK)
    try:
        while True:
            os.write(w, b"x")
    except BlockingIOError:
        fcntl.fcntl(w, fcntl.F_SETFL, flags)
        os.write(control_fd, b"stop\n")
        os._exit(0)

p = subprocess.Popen(
    [chronon, "run", "-p", str(os.getpid()), "--blocking", "-r", "max",
     "-d", "10s", "-f", "speedscope", "-o", output,
    "--control", "fifo:" + control],
    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=w)
try:
    returncode = p.wait(timeout=10)
except subprocess.TimeoutExpired:
    p.kill(); p.wait()
    os.kill(filler, signal.SIGKILL)
    os.waitpid(filler, 0)
    raise AssertionError("Chronon blocked on its parent's stderr pipe")
if returncode != 0:
    os.kill(filler, signal.SIGKILL)
    os.waitpid(filler, 0)
assert returncode == 0
_, status = os.waitpid(filler, 0)
assert os.waitstatus_to_exitcode(status) == 0

# Popen inherited this open file description from the target parent. Chronon
# must not leave the target's endpoint non-blocking when it avoids the deadlock.
assert not fcntl.fcntl(w, fcntl.F_GETFL) & os.O_NONBLOCK
os.close(w)
stderr = os.read(r, capacity)
os.close(r)
assert len(stderr) == capacity
with open(output) as f:
    assert any(item.get("samples") for item in json.load(f)["profiles"])
"#;

    let mut parent = Command::new(python_path())
        .args(["-c", script])
        .arg(chronon_binary_path())
        .arg(&profile)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    if parent
        .wait_timeout(Duration::from_secs(15))
        .unwrap()
        .is_none()
    {
        let _ = parent.kill();
        panic!("parent/profiler deadlocked");
    }
    let output = parent.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

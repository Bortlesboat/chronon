use std::process::{Command, Stdio};
use std::time::Duration;

use chronon_process::children::{discover_children, ChildProcessMonitor};
use chronon_process::Pid;

use super::support::*;

struct NativeSleeper {
    child: std::process::Child,
    _directory: tempfile::TempDir,
}

impl NativeSleeper {
    fn spawn() -> Self {
        let directory = tempfile::tempdir().expect("create native sleeper directory");
        let source_path = directory.path().join("sleeper.c");
        let binary_path = directory.path().join("chronon-test-sleeper");
        std::fs::write(
            &source_path,
            "#include <unistd.h>\nint main(void) { pause(); return 0; }\n",
        )
        .expect("write native sleeper source");
        let output = Command::new("cc")
            .arg("-o")
            .arg(&binary_path)
            .arg(&source_path)
            .output()
            .expect("compile native sleeper");
        assert!(
            output.status.success(),
            "native sleeper compilation failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let child = Command::new(binary_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn native sleeper");
        Self {
            child,
            _directory: directory,
        }
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }
}

impl Drop for NativeSleeper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_ready_sleep_fixture() -> PythonFixture {
    let (fixture, _stream) = spawn_ready_python_fixture(scripts::READY_AND_SLEEP, b"ready")
        .expect("spawn ready python fixture");
    fixture
}

fn raw_children(pid: i32) -> chronon::Result<Vec<i32>> {
    Ok(discover_children(Pid::from_raw(pid))?
        .into_iter()
        .map(Pid::as_raw)
        .collect())
}

fn wait_until_monitor_sees(
    monitor: &mut ChildProcessMonitor,
    seen: &mut Vec<Pid>,
    expected: &[i32],
) -> chronon::Result<()> {
    for _ in 0..MAX_TRIES {
        for pid in monitor.poll()? {
            if !seen.contains(&pid) {
                seen.push(pid);
            }
        }
        if expected
            .iter()
            .all(|pid| seen.contains(&Pid::from_raw(*pid)))
        {
            return Ok(());
        }
        std::thread::sleep(RETRY_DELAY);
    }

    panic!(
        "Monitor did not observe expected PIDs {:?}; seen {:?}",
        expected, seen
    );
}

fn parse_ready_pids(response: &[u8]) -> Vec<i32> {
    let response_str = String::from_utf8_lossy(response);
    let pids_str = response_str
        .lines()
        .find(|line| line.starts_with("ready:"))
        .and_then(|line| line.strip_prefix("ready:"))
        .map(str::trim)
        .expect("ready line");

    pids_str
        .split(',')
        .filter_map(|value| value.trim().parse().ok())
        .collect()
}

#[test]
fn test_discover_children_finds_child() -> chronon::Result<()> {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    // WHEN
    let children = raw_children(std::process::id() as i32)?;

    // THEN
    assert!(
        children.contains(&fixture.pid()),
        "Expected pid {} in children {:?}",
        fixture.pid(),
        children
    );
    Ok(())
}

#[test]
fn test_discover_children_nonexistent_pid() {
    // GIVEN/WHEN
    assert!(raw_children(999_999_999).is_err());
}

#[test]
fn test_discover_children_multiple() -> chronon::Result<()> {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket, time, subprocess, sys, os

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

# Spawn two children and report their PIDs
children = []
for _ in range(2):
    p = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(60)"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    children.append(p)

pids = ",".join(str(c.pid) for c in children)
sock.sendall(f"ready:{{pids}}\n".encode())
time.sleep(10_000)
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("accept");
    let response = wait_for_signal(&mut stream, b"ready:").expect("ready");
    let grandchild_pids = parse_ready_pids(&response);

    // WHEN
    let children = raw_children(fixture.pid())?;

    // THEN
    for gp in &grandchild_pids {
        assert!(
            children.contains(gp),
            "Expected grandchild pid {} in fixture children {:?}",
            gp,
            children
        );
    }

    // AND
    let our_children = raw_children(std::process::id() as i32)?;
    for gp in &grandchild_pids {
        assert!(
            !our_children.contains(gp),
            "Grandchild {} should not appear in our direct children {:?}",
            gp,
            our_children
        );
    }
    Ok(())
}

#[test]
fn test_discover_children_exited_child_gone() -> chronon::Result<()> {
    // GIVEN
    let child = Command::new("sleep")
        .arg("0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let pid = child.id() as i32;

    let mut child = child;
    child.wait().expect("wait");
    std::thread::sleep(Duration::from_millis(100));

    // WHEN
    let children = raw_children(std::process::id() as i32)?;

    // THEN
    assert!(
        !children.contains(&pid),
        "Exited child {} should not appear in {:?}",
        pid,
        children
    );
    Ok(())
}

#[test]
fn test_monitor_discovers_new_child() -> Result<(), Box<dyn std::error::Error>> {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    let mut monitor = ChildProcessMonitor::new(Pid::from_raw(std::process::id() as i32));
    let mut seen = Vec::new();

    // WHEN
    wait_until_monitor_sees(&mut monitor, &mut seen, &[fixture.pid()])?;

    // THEN
    assert!(
        seen.contains(&Pid::from_raw(fixture.pid())),
        "Expected {} in seen {:?}",
        fixture.pid(),
        seen
    );
    assert!(!seen.is_empty());
    Ok(())
}

#[test]
fn test_monitor_deduplicates() -> Result<(), Box<dyn std::error::Error>> {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    let mut monitor = ChildProcessMonitor::new(Pid::from_raw(std::process::id() as i32));
    let mut seen = Vec::new();

    // WHEN
    wait_until_monitor_sees(&mut monitor, &mut seen, &[fixture.pid()])?;

    let second = monitor.poll()?;

    // THEN
    assert!(
        !second.contains(&Pid::from_raw(fixture.pid())),
        "PID {} should not appear twice, second poll: {:?}",
        fixture.pid(),
        second
    );
    Ok(())
}

#[test]
fn test_monitor_accumulates_seen_pids() -> Result<(), Box<dyn std::error::Error>> {
    // GIVEN
    let fixture1 = spawn_ready_sleep_fixture();

    let mut monitor = ChildProcessMonitor::new(Pid::from_raw(std::process::id() as i32));
    let mut seen = Vec::new();
    wait_until_monitor_sees(&mut monitor, &mut seen, &[fixture1.pid()])?;

    let fixture2 = spawn_ready_sleep_fixture();

    // WHEN
    wait_until_monitor_sees(&mut monitor, &mut seen, &[fixture1.pid(), fixture2.pid()])?;

    // THEN
    let seen: Vec<i32> = seen.iter().map(|pid| pid.as_raw()).collect();
    assert!(
        seen.contains(&fixture1.pid()),
        "First child {} missing from seen {:?}",
        fixture1.pid(),
        seen
    );
    assert!(
        seen.contains(&fixture2.pid()),
        "Second child {} missing from seen {:?}",
        fixture2.pid(),
        seen
    );
    Ok(())
}

#[test]
fn test_is_python_process_on_python_child() -> chronon::Result<()> {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    // WHEN/THEN
    assert!(
        chronon::is_python_process(fixture.pid())?,
        "Python fixture should be detected as Python"
    );
    Ok(())
}

#[test]
fn test_is_python_process_on_non_python() -> chronon::Result<()> {
    // GIVEN
    let sleeper = NativeSleeper::spawn();
    let pid = sleeper.pid();

    // WHEN/THEN
    assert!(
        !chronon::is_python_process(pid)?,
        "native sleeper should not be detected as Python"
    );
    Ok(())
}

#[test]
fn test_monitor_with_python_filter() -> Result<(), Box<dyn std::error::Error>> {
    // GIVEN
    let py_fixture = spawn_ready_sleep_fixture();

    let native_sleeper = NativeSleeper::spawn();
    let native_pid = native_sleeper.pid();

    let mut monitor = ChildProcessMonitor::new(Pid::from_raw(std::process::id() as i32));
    let mut seen = Vec::new();
    wait_until_monitor_sees(&mut monitor, &mut seen, &[py_fixture.pid(), native_pid])?;

    // WHEN
    let process_kinds = seen
        .iter()
        .copied()
        .map(Pid::as_raw)
        .filter(|pid| *pid == py_fixture.pid() || *pid == native_pid)
        .map(|pid| {
            chronon::is_python_process(pid)
                .map(|is_python| (pid, is_python))
                .map_err(chronon::Error::from)
        })
        .collect::<chronon::Result<Vec<_>>>()?;
    let python_pids: Vec<i32> = process_kinds
        .into_iter()
        .filter_map(|(pid, is_python)| is_python.then_some(pid))
        .collect();

    // THEN
    assert!(
        python_pids.contains(&py_fixture.pid()),
        "Python child {} should be in python_pids {:?}",
        py_fixture.pid(),
        python_pids
    );
    assert!(
        !python_pids.contains(&native_pid),
        "native child {} should NOT be in python_pids {:?}",
        native_pid,
        python_pids
    );
    Ok(())
}

use std::process::{Command, Stdio};
use std::time::Duration;

use chronon::children::{discover_children, ChildProcessMonitor};

use super::support::*;

fn spawn_ready_sleep_fixture() -> PythonFixture {
    let (fixture, _stream) = spawn_ready_python_fixture(scripts::READY_AND_SLEEP, b"ready")
        .expect("spawn ready python fixture");
    fixture
}

fn wait_until_monitor_sees(monitor: &mut ChildProcessMonitor, expected: &[i32]) {
    for _ in 0..MAX_TRIES {
        monitor.poll();
        if expected.iter().all(|pid| monitor.seen_pids().contains(pid)) {
            return;
        }
        std::thread::sleep(RETRY_DELAY);
    }

    panic!(
        "Monitor did not observe expected PIDs {:?}; seen {:?}",
        expected,
        monitor.seen_pids()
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
fn test_discover_children_finds_child() {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    // WHEN
    let children = discover_children(std::process::id() as i32);

    // THEN
    assert!(
        children.contains(&fixture.pid()),
        "Expected pid {} in children {:?}",
        fixture.pid(),
        children
    );
}

#[test]
fn test_discover_children_nonexistent_pid() {
    // GIVEN/WHEN
    let children = discover_children(999_999_999);

    // THEN
    assert!(children.is_empty());
}

#[test]
fn test_discover_children_multiple() {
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
    let children = discover_children(fixture.pid());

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
    let our_children = discover_children(std::process::id() as i32);
    for gp in &grandchild_pids {
        assert!(
            !our_children.contains(gp),
            "Grandchild {} should not appear in our direct children {:?}",
            gp,
            our_children
        );
    }
}

#[test]
fn test_discover_children_exited_child_gone() {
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
    let children = discover_children(std::process::id() as i32);

    // THEN
    assert!(
        !children.contains(&pid),
        "Exited child {} should not appear in {:?}",
        pid,
        children
    );
}

#[test]
fn test_monitor_discovers_new_child() {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    let mut monitor =
        ChildProcessMonitor::new(std::process::id() as i32, Duration::from_millis(50));

    // WHEN
    wait_until_monitor_sees(&mut monitor, &[fixture.pid()]);

    // THEN
    assert!(
        monitor.seen_pids().contains(&fixture.pid()),
        "Expected {} in seen {:?}",
        fixture.pid(),
        monitor.seen_pids()
    );
    assert!(monitor.seen_count() >= 1);
}

#[test]
fn test_monitor_deduplicates() {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    let mut monitor =
        ChildProcessMonitor::new(std::process::id() as i32, Duration::from_millis(50));

    // WHEN
    wait_until_monitor_sees(&mut monitor, &[fixture.pid()]);

    let second = monitor.poll();

    // THEN
    assert!(
        !second.contains(&fixture.pid()),
        "PID {} should not appear twice, second poll: {:?}",
        fixture.pid(),
        second
    );
}

#[test]
fn test_monitor_accumulates_seen_pids() {
    // GIVEN
    let fixture1 = spawn_ready_sleep_fixture();

    let mut monitor =
        ChildProcessMonitor::new(std::process::id() as i32, Duration::from_millis(50));
    wait_until_monitor_sees(&mut monitor, &[fixture1.pid()]);

    let fixture2 = spawn_ready_sleep_fixture();

    // WHEN
    wait_until_monitor_sees(&mut monitor, &[fixture1.pid(), fixture2.pid()]);

    // THEN
    let seen: Vec<i32> = monitor.seen_pids().to_vec();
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
}

#[test]
fn test_is_python_process_on_python_child() {
    // GIVEN
    let fixture = spawn_ready_sleep_fixture();

    // WHEN/THEN
    assert!(
        chronon::is_python_process(fixture.pid()),
        "Python fixture should be detected as Python"
    );
}

#[test]
fn test_is_python_process_on_non_python() {
    // GIVEN
    let child = Command::new("sleep")
        .arg("60")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let pid = child.id() as i32;
    let _guard = scopeguard::guard(child, |mut c| {
        let _ = c.kill();
        let _ = c.wait();
    });

    // WHEN/THEN
    assert!(
        !chronon::is_python_process(pid),
        "sleep process should not be detected as Python"
    );
}

#[test]
fn test_monitor_with_python_filter() {
    // GIVEN
    let py_fixture = spawn_ready_sleep_fixture();

    let sleep_child = Command::new("sleep")
        .arg("60")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let sleep_pid = sleep_child.id() as i32;
    let _guard = scopeguard::guard(sleep_child, |mut c| {
        let _ = c.kill();
        let _ = c.wait();
    });

    let mut monitor =
        ChildProcessMonitor::new(std::process::id() as i32, Duration::from_millis(50));
    wait_until_monitor_sees(&mut monitor, &[py_fixture.pid(), sleep_pid]);

    // WHEN
    let python_pids: Vec<i32> = monitor
        .seen_pids()
        .iter()
        .copied()
        .filter(|&pid| chronon::is_python_process(pid))
        .collect();

    // THEN
    assert!(
        python_pids.contains(&py_fixture.pid()),
        "Python child {} should be in python_pids {:?}",
        py_fixture.pid(),
        python_pids
    );
    assert!(
        !python_pids.contains(&sleep_pid),
        "sleep child {} should NOT be in python_pids {:?}",
        sleep_pid,
        python_pids
    );
}

#[cfg(target_os = "linux")]
use super::shutdown_profiled_child;
use super::{kill_direct_children_best_effort, kill_pid_best_effort, ProcessWatch};
use chronon_process::state::{process_liveness, ProcessLiveness};
use chronon_process::Pid;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn process_is_alive(pid: i32) -> bool {
    matches!(
        process_liveness(Pid::from_raw(pid)),
        Ok(ProcessLiveness::Alive)
    )
}

fn wait_until_all_gone(pids: &[i32], timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && pids.iter().any(|&pid| process_is_alive(pid)) {
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn kill_pid_best_effort_swallows_already_gone_process() {
    // PID well above any plausibly-allocated value.
    kill_pid_best_effort(999_999_999);
}

#[test]
#[cfg(unix)]
fn kill_pid_best_effort_kills_live_process() {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep child");
    let pid = child.id() as i32;
    assert!(process_is_alive(pid));

    kill_pid_best_effort(pid);
    wait_until_all_gone(&[pid], Duration::from_secs(5));

    assert!(
        !process_is_alive(pid),
        "kill_pid_best_effort should kill {pid}"
    );
    let _ = child.wait();
}

#[test]
#[cfg(target_os = "linux")]
fn kill_direct_children_best_effort_kills_wrapper_children() {
    use std::io::{BufRead, BufReader};

    // A wrapper that forks two children, prints both PIDs in a single
    // line, then waits for them. Killing direct children of the wrapper
    // should take both down.
    let mut wrapper = Command::new("sh")
        .arg("-c")
        .arg("sleep 30 & C1=$! ; sleep 30 & C2=$! ; printf '%d %d\\n' \"$C1\" \"$C2\" ; wait")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wrapper");

    let stdout = wrapper.stdout.take().expect("wrapper stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read child pids line");
    let child_pids: Vec<i32> = line
        .split_whitespace()
        .map(|s| s.parse::<i32>().expect("parse child pid"))
        .collect();
    assert_eq!(child_pids.len(), 2, "expected two child pids, got {line:?}");
    for &pid in &child_pids {
        assert!(process_is_alive(pid), "child {pid} should be alive");
    }

    kill_direct_children_best_effort(wrapper.id() as i32);
    wait_until_all_gone(&child_pids, Duration::from_secs(5));

    for pid in child_pids {
        assert!(
            !process_is_alive(pid),
            "child {pid} should have been killed by kill_direct_children_best_effort"
        );
    }

    let _ = wrapper.kill();
    let _ = wrapper.wait();
}

#[test]
fn kill_direct_children_best_effort_no_op_for_dead_root() {
    kill_direct_children_best_effort(999_999_999);
}

#[test]
#[cfg(target_os = "linux")]
fn shutdown_profiled_child_kills_reparented_python_child() {
    use std::io::{BufRead, BufReader};

    // Wrapper backgrounds a long-lived child and exits without waiting.
    // The child gets reparented to init, mirroring `python script.py &`
    // wrappers in the wild. The integration tests can't reach this
    // branch because their wrappers all `wait`.
    let mut wrapper = Command::new("sh")
        .arg("-c")
        .arg("sleep 60 & C=$! ; printf '%d\\n' \"$C\"")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wrapper");

    let stdout = wrapper.stdout.take().expect("wrapper stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read child pid");
    let child_pid: i32 = line.trim().parse().expect("parse child pid");

    wrapper.wait().expect("wrapper exits on its own");
    assert!(
        process_is_alive(child_pid),
        "backgrounded child {child_pid} should outlive the wrapper"
    );

    shutdown_profiled_child(&mut wrapper, child_pid);
    // SIGKILL delivery to the reparented child is async, so poll briefly.
    wait_until_all_gone(&[child_pid], Duration::from_secs(5));

    assert!(
        !process_is_alive(child_pid),
        "shutdown_profiled_child should kill the reparented child {child_pid}"
    );
}

#[test]
fn immediate_exit_confirmation_detects_child_exit() {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep child");

    let mut watch = ProcessWatch::new(child.id() as i32, false);
    assert!(!watch.poll_authoritative_exit());

    child.kill().expect("kill child");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_exit = false;
    while Instant::now() < deadline {
        if watch.confirm_process_exit_immediate().is_some() {
            saw_exit = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let _ = child.wait();
    assert!(saw_exit, "process watch should confirm child exit promptly");
}

#[test]
fn immediate_exit_confirmation_uses_process_exists_fallback_without_watcher() {
    let mut watch = ProcessWatch::new(999_999_999, false);
    assert_eq!(
        watch.confirm_process_exit_immediate(),
        Some("immediate process liveness fallback")
    );
}

#[test]
fn periodic_exit_confirmation_detects_child_exit_on_probe() {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("sleep 30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep child");

    let mut watch = ProcessWatch::new(child.id() as i32, false);

    child.kill().expect("kill child");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut source = None;
    while Instant::now() < deadline {
        source = watch.confirm_process_exit_periodic();
        if source.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let _ = child.wait();
    assert!(
        source.is_some(),
        "periodic confirmation should detect child exit"
    );
}

#[test]
fn periodic_exit_confirmation_throttles_process_exists_fallback() {
    let mut watch = ProcessWatch::new(999_999_999, false);
    watch.exit_watcher = None;

    assert_eq!(
        watch.confirm_process_exit_periodic(),
        Some("periodic process liveness fallback")
    );
    assert_eq!(
        watch.confirm_process_exit_periodic(),
        None,
        "periodic fallback should respect the probe interval"
    );

    watch.last_exit_probe = Some(
        Instant::now()
            .checked_sub(super::PROCESS_GONE_PROBE_INTERVAL + Duration::from_millis(1))
            .expect("construct elapsed instant"),
    );
    assert_eq!(
        watch.confirm_process_exit_periodic(),
        Some("periodic process liveness fallback")
    );
}

#[cfg(target_os = "linux")]
use super::shutdown_profiled_child_with_reaped_root_exit;
use super::{kill_direct_children_best_effort, kill_pid_best_effort, ProcessWatch};
#[cfg(target_os = "macos")]
use crate::profiler::run::lifecycle::shutdown_profiled_child_with_reaped_root_exit;
use chronon_process::state::{process_liveness, ProcessLiveness};
use chronon_process::Pid;
#[cfg(target_os = "macos")]
use chronon_suspend::ProcessExit;
#[cfg(target_os = "macos")]
use std::io::{BufRead, BufReader};
#[cfg(target_os = "macos")]
use std::os::unix::process::CommandExt;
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

#[cfg(target_os = "macos")]
fn in_group(pid: i32, group_id: i32) -> bool {
    matches!(
        nix::unistd::getpgid(Some(Pid::from_raw(pid))),
        Ok(actual) if actual == Pid::from_raw(group_id)
    )
}

#[cfg(target_os = "macos")]
struct SpawnedGroup {
    root: std::process::Child,
    member_pid: Option<i32>,
}

#[cfg(target_os = "macos")]
impl Drop for SpawnedGroup {
    fn drop(&mut self) {
        let group_id = self.root.id() as i32;
        let root_owned =
            chronon_process::state::child_has_exited_without_reaping(&self.root).is_ok();
        if root_owned {
            let _ = nix::sys::signal::killpg(
                Pid::from_raw(group_id),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = self.root.kill();
        let _ = self.root.wait();
        if let Some(pid) = self.member_pid {
            wait_until_all_gone(&[pid], Duration::from_secs(16));
        }
    }
}

#[cfg(target_os = "macos")]
fn spawn_group_with_sleeper(script: &str) -> SpawnedGroup {
    let root = Command::new("sh")
        .arg("-c")
        .arg(script)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn process group");
    let mut group = SpawnedGroup {
        root,
        member_pid: None,
    };
    let stdout = group.root.stdout.take().expect("root stdout");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read sleeper pid");
    let member_pid = line.trim().parse().expect("parse sleeper pid");
    group.member_pid = Some(member_pid);
    assert!(in_group(member_pid, group.root.id() as i32));
    group
}

#[test]
#[cfg(target_os = "macos")]
fn shutdown_profiled_child_kills_group_after_root_exit() {
    let mut group = spawn_group_with_sleeper("sleep 15 & C=$!; printf '%d\\n' \"$C\"; exit 7");
    let root_pid = group.root.id() as i32;
    let member_pid = group.member_pid.expect("sleeper pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !chronon_process::state::child_has_exited_without_reaping(&group.root)
        .expect("inspect root without reaping")
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        chronon_process::state::child_has_exited_without_reaping(&group.root)
            .expect("inspect exited root"),
        "root did not exit"
    );
    assert!(
        process_is_alive(member_pid),
        "sleeper exited before cleanup"
    );

    let exit = shutdown_profiled_child_with_reaped_root_exit(&mut group.root, root_pid, None, None);
    assert_eq!(exit, Some(ProcessExit::Exited(7)));
    wait_until_all_gone(&[member_pid], Duration::from_secs(5));
    assert!(
        !process_is_alive(member_pid),
        "sleeper survived group cleanup"
    );
}

#[test]
#[cfg(target_os = "macos")]
fn shutdown_profiled_child_preserves_exit_after_stopping_child() {
    let mut group =
        spawn_group_with_sleeper("sleep 15 & C=$!; printf '%d\\n' \"$C\"; wait \"$C\"; exit 5");
    let root_pid = group.root.id() as i32;
    let member_pid = group.member_pid.expect("sleeper pid");
    assert!(
        process_is_alive(member_pid),
        "sleeper exited before cleanup"
    );
    assert!(
        !chronon_process::state::child_has_exited_without_reaping(&group.root)
            .expect("inspect running root"),
        "root exited before forced cleanup"
    );

    let exit = shutdown_profiled_child_with_reaped_root_exit(&mut group.root, root_pid, None, None);
    assert_eq!(exit, Some(ProcessExit::Exited(5)));
    wait_until_all_gone(&[member_pid], Duration::from_secs(5));
    assert!(
        !process_is_alive(member_pid),
        "sleeper survived group cleanup"
    );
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
    let watcher = chronon_process::state::ProcessExitWatcher::try_new(Pid::from_raw(child_pid))
        .expect("retain followed child handle");

    wrapper.wait().expect("wrapper exits on its own");
    assert!(
        process_is_alive(child_pid),
        "backgrounded child {child_pid} should outlive the wrapper"
    );

    shutdown_profiled_child_with_reaped_root_exit(&mut wrapper, child_pid, Some(&watcher), None);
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

use std::collections::HashMap;

use chronon::{ProfilingMode, ThreadStatus, UnwinderConfig};

use super::support::*;

#[test]
fn test_thread_status_cpu_detection() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = scripts::SLEEPER_BUSY.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(
        &mut stream,
        &[b"ready:main", b"ready:sleeper", b"ready:busy"],
    )
    .expect("Failed to receive ready signals");
    let (sleeper_tid, busy_tid) = parse_thread_tids(&response);
    let config = UnwinderConfig {
        profiling: chronon::ProfilingConfig {
            mode: ProfilingMode::Cpu,
            skip_non_matching_threads: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init unwinder");

    // WHEN
    let mut statuses = HashMap::new();
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            statuses = get_thread_statuses(&traces);
            if statuses.contains_key(&sleeper_tid)
                && statuses.contains_key(&busy_tid)
                && !statuses[&sleeper_tid].contains(ThreadStatus::ON_CPU)
                && statuses[&busy_tid].contains(ThreadStatus::ON_CPU)
            {
                break;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    // THEN
    assert!(
        statuses.contains_key(&sleeper_tid),
        "Sleeper thread not found"
    );
    assert!(statuses.contains_key(&busy_tid), "Busy thread not found");
    assert!(
        !statuses[&sleeper_tid].contains(ThreadStatus::ON_CPU),
        "Sleeper should be off CPU"
    );
    assert!(
        statuses[&busy_tid].contains(ThreadStatus::ON_CPU),
        "Busy should be on CPU"
    );
}

#[test]
fn test_thread_status_gil_detection() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = scripts::SLEEPER_BUSY.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(
        &mut stream,
        &[b"ready:main", b"ready:sleeper", b"ready:busy"],
    )
    .expect("Failed to receive ready signals");
    let (sleeper_tid, busy_tid) = parse_thread_tids(&response);
    let config = UnwinderConfig {
        profiling: chronon::ProfilingConfig {
            mode: ProfilingMode::Gil,
            skip_non_matching_threads: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if GIL detection not supported (Python < 3.15)
    if unwinder.debug_offsets().thread_state.holds_gil.is_none() {
        eprintln!(
            "Skipping test_thread_status_gil_detection: Python {} lacks holds_gil offset",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init unwinder");

    // WHEN
    let mut statuses = HashMap::new();
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            statuses = get_thread_statuses(&traces);
            if statuses.contains_key(&sleeper_tid)
                && statuses.contains_key(&busy_tid)
                && !statuses[&sleeper_tid].contains(ThreadStatus::HAS_GIL)
                && statuses[&busy_tid].contains(ThreadStatus::HAS_GIL)
            {
                break;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    // THEN
    assert!(
        statuses.contains_key(&sleeper_tid),
        "Sleeper thread {} not found. Available: {:?}",
        sleeper_tid,
        statuses.keys().collect::<Vec<_>>()
    );
    assert!(
        statuses.contains_key(&busy_tid),
        "Busy thread {} not found. Available: {:?}",
        busy_tid,
        statuses.keys().collect::<Vec<_>>()
    );
    assert!(
        !statuses[&sleeper_tid].contains(ThreadStatus::HAS_GIL),
        "Sleeper should not have GIL. Status: {:?}",
        statuses[&sleeper_tid]
    );
    assert!(
        statuses[&busy_tid].contains(ThreadStatus::HAS_GIL),
        "Busy thread should have GIL. Status: {:?}",
        statuses[&busy_tid]
    );
}

#[test]
fn test_thread_status_all_mode() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = scripts::SLEEPER_BUSY.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(
        &mut stream,
        &[b"ready:main", b"ready:sleeper", b"ready:busy"],
    )
    .expect("Failed to receive ready signals");
    let (sleeper_tid, busy_tid) = parse_thread_tids(&response);
    let config = UnwinderConfig {
        profiling: chronon::ProfilingConfig {
            mode: ProfilingMode::All,
            skip_non_matching_threads: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test if GIL detection not supported (Python < 3.15)
    if unwinder.debug_offsets().thread_state.holds_gil.is_none() {
        eprintln!(
            "Skipping test_thread_status_all_mode: Python {} lacks holds_gil offset",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init unwinder");

    // WHEN
    let mut statuses = HashMap::new();
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            statuses = get_thread_statuses(&traces);
            if statuses.contains_key(&sleeper_tid)
                && statuses.contains_key(&busy_tid)
                && !statuses[&sleeper_tid].contains(ThreadStatus::ON_CPU)
                && !statuses[&sleeper_tid].contains(ThreadStatus::HAS_GIL)
                && statuses[&busy_tid].contains(ThreadStatus::ON_CPU)
                && statuses[&busy_tid].contains(ThreadStatus::HAS_GIL)
            {
                break;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    // THEN
    assert!(
        statuses.contains_key(&sleeper_tid),
        "Sleeper thread not found"
    );
    assert!(statuses.contains_key(&busy_tid), "Busy thread not found");
    assert!(
        !statuses[&sleeper_tid].contains(ThreadStatus::ON_CPU),
        "Sleeper should be off CPU"
    );
    assert!(
        !statuses[&sleeper_tid].contains(ThreadStatus::HAS_GIL),
        "Sleeper should not have GIL"
    );
    assert!(
        statuses[&busy_tid].contains(ThreadStatus::ON_CPU),
        "Busy should be on CPU"
    );
    assert!(
        statuses[&busy_tid].contains(ThreadStatus::HAS_GIL),
        "Busy should have GIL"
    );
}

#[test]
fn test_thread_status_exception() {
    if !supports_exception_detection() {
        eprintln!(
            "Skipping test_thread_status_exception: requires Python 3.15 for exception detection"
        );
        return;
    }

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import time, sys, socket, threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def exception_thread():
    tid = threading.get_native_id()
    sock.sendall(f'ready:exception:{{tid}}\n'.encode())
    try:
        raise ValueError("test exception")
    except ValueError:
        while True:
            time.sleep(0.01)

def normal_thread():
    tid = threading.get_native_id()
    sock.sendall(f'ready:normal:{{tid}}\n'.encode())
    while True:
        sum(range(1000))

t1 = threading.Thread(target=exception_thread)
t2 = threading.Thread(target=normal_thread)
t1.start()
t2.start()
sock.sendall(b'ready:main\n')
t1.join()
t2.join()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(
        &mut stream,
        &[b"ready:main", b"ready:exception", b"ready:normal"],
    )
    .expect("Failed to receive ready signals");
    let (exception_tid, normal_tid) = parse_exception_tids(&response);
    let config = UnwinderConfig {
        profiling: chronon::ProfilingConfig {
            mode: ProfilingMode::All,
            skip_non_matching_threads: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init unwinder");

    // WHEN
    let mut statuses = HashMap::new();
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            statuses = get_thread_statuses(&traces);
            if statuses.contains_key(&exception_tid)
                && statuses.contains_key(&normal_tid)
                && statuses[&exception_tid].contains(ThreadStatus::HAS_EXCEPTION)
                && !statuses[&normal_tid].contains(ThreadStatus::HAS_EXCEPTION)
            {
                break;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    // THEN
    assert!(
        statuses.contains_key(&exception_tid),
        "Exception thread {} not found. Available threads: {:?}",
        exception_tid,
        statuses.keys().collect::<Vec<_>>()
    );
    assert!(
        statuses.contains_key(&normal_tid),
        "Normal thread {} not found. Available threads: {:?}",
        normal_tid,
        statuses.keys().collect::<Vec<_>>()
    );
    assert!(
        statuses[&exception_tid].contains(ThreadStatus::HAS_EXCEPTION),
        "Exception thread should have HAS_EXCEPTION flag. Status: {:?}",
        statuses[&exception_tid]
    );
    assert!(
        !statuses[&normal_tid].contains(ThreadStatus::HAS_EXCEPTION),
        "Normal thread should not have HAS_EXCEPTION flag. Status: {:?}",
        statuses[&normal_tid]
    );
}

/// Spawn the sleeper/busy fixture and return it with the sleeper and busy TIDs.
#[cfg(target_os = "linux")]
fn spawn_sleeper_busy() -> (PythonFixture, u64, u64) {
    let (listener, port) = create_server_socket_ephemeral();
    let script = scripts::SLEEPER_BUSY.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(
        &mut stream,
        &[b"ready:main", b"ready:sleeper", b"ready:busy"],
    )
    .expect("Failed to receive ready signals");
    let (sleeper_tid, busy_tid) = parse_thread_tids(&response);
    (fixture, sleeper_tid, busy_tid)
}

/// Collect native-only thread statuses over several samples.
///
/// Each thread keeps the union of the flags it was reported with.
#[cfg(target_os = "linux")]
fn native_only_statuses(
    pid: i32,
    profiling: chronon::ProfilingConfig,
) -> HashMap<u64, ThreadStatus> {
    let config = UnwinderConfig {
        profiling,
        ..Default::default()
    };
    let mut unwinder =
        chronon_unwind::NativeOnlyUnwinder::new(pid, config).expect("Failed to create unwinder");
    unwinder.init().expect("Failed to init unwinder");
    let mut statuses: HashMap<u64, ThreadStatus> = HashMap::new();
    for _ in 0..MAX_TRIES {
        unwinder
            .sample_all_threads(|sample| {
                *statuses.entry(sample.thread_id.as_u64()).or_default() |= sample.status;
                Ok(())
            })
            .expect("Failed to sample threads");
        std::thread::sleep(RETRY_DELAY);
    }
    unwinder.detach().expect("Failed to detach");
    statuses
}

#[cfg(target_os = "linux")]
#[test]
fn test_native_only_wall_mode_reports_no_cpu_state() {
    // GIVEN
    let (fixture, sleeper_tid, busy_tid) = spawn_sleeper_busy();
    let mut profiling = chronon::ProfilingConfig::default();
    profiling.set_mode(ProfilingMode::Wall);

    // WHEN
    let statuses = native_only_statuses(fixture.pid(), profiling);

    // THEN
    // Wall mode keeps every thread and, like the Python path, reports no CPU
    // state.
    assert!(
        statuses.contains_key(&sleeper_tid),
        "Sleeper thread not found"
    );
    assert!(statuses.contains_key(&busy_tid), "Busy thread not found");
    assert!(
        statuses.values().all(ThreadStatus::is_empty),
        "Wall mode should not report CPU state: {statuses:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_native_only_cpu_mode_honours_skip_non_matching_threads() {
    // GIVEN
    let (fixture, sleeper_tid, busy_tid) = spawn_sleeper_busy();
    let profiling = chronon::ProfilingConfig {
        mode: ProfilingMode::Cpu,
        skip_non_matching_threads: false,
        ..Default::default()
    };

    // WHEN
    let statuses = native_only_statuses(fixture.pid(), profiling);

    // THEN
    assert!(
        statuses.contains_key(&sleeper_tid),
        "Off-CPU sleeper should be kept when filtering is disabled: {statuses:?}"
    );
    assert!(
        !statuses[&sleeper_tid].contains(ThreadStatus::ON_CPU),
        "Sleeper should be off CPU"
    );
    assert!(
        statuses
            .get(&busy_tid)
            .is_some_and(|status| status.contains(ThreadStatus::ON_CPU)),
        "Busy should be on CPU: {statuses:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_native_only_cpu_mode_skips_off_cpu_threads_by_default() {
    // GIVEN
    let (fixture, sleeper_tid, busy_tid) = spawn_sleeper_busy();
    let mut profiling = chronon::ProfilingConfig::default();
    profiling.set_mode(ProfilingMode::Cpu);

    // WHEN
    let statuses = native_only_statuses(fixture.pid(), profiling);

    // THEN
    assert!(
        !statuses.contains_key(&sleeper_tid),
        "Off-CPU sleeper should be skipped: {statuses:?}"
    );
    assert!(
        statuses
            .get(&busy_tid)
            .is_some_and(|status| status.contains(ThreadStatus::ON_CPU)),
        "Busy should be on CPU: {statuses:?}"
    );
}

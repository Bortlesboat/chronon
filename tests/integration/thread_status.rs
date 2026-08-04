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
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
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
    if !unwinder.debug_offsets().thread_state.holds_gil.is_some() {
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

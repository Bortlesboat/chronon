use chronon::{ProfilingMode, ThreadStatus, UnwinderConfig};

use super::support::*;

#[test]
fn test_thread_status_exception_mode_filtering() {
    if !supports_exception_detection() {
        eprintln!("Skipping test_thread_status_exception_mode_filtering: requires Python 3.15+ for exception detection");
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
    let (exception_tid, _normal_tid) = parse_exception_tids(&response);
    let config = UnwinderConfig {
        profiling: chronon::ProfilingConfig {
            mode: ProfilingMode::Exception,
            skip_non_matching_threads: true,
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
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            let statuses = get_thread_statuses(&traces);

            // THEN
            if statuses.contains_key(&exception_tid) {
                assert!(
                    statuses.len() <= 2,
                    "Exception mode should filter non-exception threads"
                );
                return;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    panic!("Never found exception thread in exception mode");
}

#[test]
fn test_except_block_has_exception() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import threading
import time

def target_thread():
    conn = socket.create_connection(("localhost", {port}))
    conn.sendall(b"ready:" + str(threading.get_native_id()).encode() + b"\n")
    try:
        raise ValueError("test")
    except ValueError:
        conn.sendall(b"in_except\n")
        while True:
            time.sleep(0.01)

t = threading.Thread(target=target_thread)
t.start()
t.join()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(&mut stream, &[b"ready:", b"in_except"])
        .expect("Failed to receive signals");
    let thread_tid: u64 = String::from_utf8_lossy(&response)
        .lines()
        .find_map(|line| {
            line.strip_prefix("ready:")
                .and_then(|s| s.trim().parse().ok())
        })
        .expect("Thread ID not received");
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

    // Skip test if exception detection not supported (Python < 3.15)
    if !unwinder.debug_offsets().supports_exception_detection() {
        eprintln!(
            "Skipping test_except_block_has_exception: Python {} lacks current_exception offset",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            let statuses = get_thread_statuses(&traces);

            // THEN
            if statuses.contains_key(&thread_tid)
                && statuses[&thread_tid].contains(ThreadStatus::HAS_EXCEPTION)
            {
                return;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    panic!("Thread in except block should have HAS_EXCEPTION flag");
}

#[test]
fn test_finally_propagating_has_exception() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import threading
import time

def target_thread():
    conn = socket.create_connection(("localhost", {port}))
    conn.sendall(b"ready:" + str(threading.get_native_id()).encode() + b"\n")
    try:
        raise ValueError("test")
    finally:
        conn.sendall(b"in_finally\n")
        while True:
            time.sleep(0.01)

t = threading.Thread(target=target_thread)
t.start()
t.join()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(&mut stream, &[b"ready:", b"in_finally"])
        .expect("Failed to receive signals");
    let thread_tid: u64 = String::from_utf8_lossy(&response)
        .lines()
        .find_map(|line| {
            line.strip_prefix("ready:")
                .and_then(|s| s.trim().parse().ok())
        })
        .expect("Thread ID not received");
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

    // Skip test if exception detection not supported (Python < 3.15)
    if !unwinder.debug_offsets().supports_exception_detection() {
        eprintln!(
            "Skipping test_finally_propagating_has_exception: Python {} lacks current_exception offset",
            unwinder.debug_offsets().version_string()
        );
        return;
    }

    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            let statuses = get_thread_statuses(&traces);

            // THEN
            if statuses.contains_key(&thread_tid)
                && statuses[&thread_tid].contains(ThreadStatus::HAS_EXCEPTION)
            {
                return;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    panic!("Thread in finally block with propagating exception should have HAS_EXCEPTION flag");
}

#[test]
fn test_finally_after_except_no_exception() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import threading
import time

def target_thread():
    conn = socket.create_connection(("localhost", {port}))
    conn.sendall(b"ready:" + str(threading.get_native_id()).encode() + b"\n")
    try:
        raise ValueError("test")
    except ValueError:
        pass
    finally:
        conn.sendall(b"in_finally\n")
        while True:
            time.sleep(0.01)

t = threading.Thread(target=target_thread)
t.start()
t.join()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(&mut stream, &[b"ready:", b"in_finally"])
        .expect("Failed to receive signals");
    let thread_tid: u64 = String::from_utf8_lossy(&response)
        .lines()
        .find_map(|line| {
            line.strip_prefix("ready:")
                .and_then(|s| s.trim().parse().ok())
        })
        .expect("Thread ID not received");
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
        .expect("Failed to init");

    // WHEN
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            let statuses = get_thread_statuses(&traces);

            // THEN
            if statuses.contains_key(&thread_tid) {
                assert!(
                    !statuses[&thread_tid].contains(ThreadStatus::HAS_EXCEPTION),
                    "Finally block after except should NOT have HAS_EXCEPTION"
                );
                return;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    panic!("Could not find thread in trace");
}

#[test]
fn test_finally_no_exception_no_flag() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import threading
import time

def target_thread():
    conn = socket.create_connection(("localhost", {port}))
    conn.sendall(b"ready:" + str(threading.get_native_id()).encode() + b"\n")
    try:
        pass  # No exception
    finally:
        conn.sendall(b"in_finally\n")
        while True:
            time.sleep(0.01)

t = threading.Thread(target=target_thread)
t.start()
t.join()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    let response = wait_for_signals(&mut stream, &[b"ready:", b"in_finally"])
        .expect("Failed to receive signals");
    let thread_tid: u64 = String::from_utf8_lossy(&response)
        .lines()
        .find_map(|line| {
            line.strip_prefix("ready:")
                .and_then(|s| s.trim().parse().ok())
        })
        .expect("Thread ID not received");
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
        .expect("Failed to init");

    // WHEN
    for _ in 0..MAX_TRIES {
        if let Ok(traces) = unwinder.get_stack_trace() {
            let statuses = get_thread_statuses(&traces);

            // THEN
            if statuses.contains_key(&thread_tid) {
                assert!(
                    !statuses[&thread_tid].contains(ThreadStatus::HAS_EXCEPTION),
                    "Finally block with no exception should NOT have HAS_EXCEPTION"
                );
                return;
            }
        }
        std::thread::sleep(RETRY_DELAY);
    }

    panic!("Could not find thread in trace");
}

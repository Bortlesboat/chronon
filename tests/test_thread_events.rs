//! Tests for structural Linux thread discovery.
//!
//! Run with:
//!   `CHRONON_TEST_PYTHON=/path/to/python3` cargo test --test `test_thread_events`
//!
//! Requires ptrace capabilities (`CAP_SYS_PTRACE` or running as root).

#![cfg(target_os = "linux")]

mod common;

use std::io::Write;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use chronon_process::NativeThreadId;
use chronon_suspend::ProcessController;
use common::{accept_with_timeout, create_server_socket_ephemeral, wait_for_signal, PythonFixture};

static TEST_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn native_tid(raw: i32) -> NativeThreadId {
    let Ok(tid) = NativeThreadId::try_from(raw) else {
        panic!("test native thread id must be positive");
    };
    tid
}

fn test_serial_guard() -> MutexGuard<'static, ()> {
    TEST_SERIAL_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .expect("test serialization lock poisoned")
}

/// Check if we have ptrace permissions.
fn can_ptrace() -> bool {
    if let Ok(scope) = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope") {
        if let Ok(level) = scope.trim().parse::<i32>() {
            return level <= 1;
        }
    }
    true
}

macro_rules! require_ptrace {
    () => {
        if !can_ptrace() {
            eprintln!("Skipping test: ptrace not available (check ptrace_scope)");
            return;
        }
    };
}

/// Test that multiple threads created in quick succession are all discovered.
#[test]
fn test_multiple_thread_creation() {
    let _serial = test_serial_guard();
    require_ptrace!();

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();

    let script = format!(
        r"
import socket
import threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
blocker = threading.Event()

# Signal ready
sock.sendall(b'ready\n')

# Wait for command
data = sock.recv(1024)
if data.strip() == b'create_threads':
    threads = []
    for i in range(3):
        def worker(n=i):
            tid = threading.get_native_id()
            sock.sendall(f'thread_{{n}}:{{tid}}\n'.encode())
            blocker.wait()
        t = threading.Thread(target=worker)
        t.start()
        threads.append(t)

    sock.sendall(b'all_created\n')
    sock.recv(1024)
"
    );

    let fixture = PythonFixture::spawn_script(&script);
    let pid = fixture.pid();

    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");

    wait_for_signal(&mut stream, b"ready\n").expect("Ready signal not received");

    // WHEN
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("Failed to seize threads");

    let initial_count = controller
        .enumerate_threads()
        .expect("Failed to enumerate initial threads")
        .len();

    // Tell Python to create 3 threads
    stream
        .write_all(b"create_threads\n")
        .expect("Failed to send command");

    wait_for_signal(&mut stream, b"all_created\n").expect("All created signal not received");
    let deadline = Instant::now() + Duration::from_secs(2);
    let final_count = loop {
        controller
            .drain_events()
            .expect("Failed to drain thread events");
        let count = controller
            .enumerate_threads()
            .expect("Failed to enumerate discovered threads")
            .len();
        if count >= initial_count + 3 || Instant::now() >= deadline {
            break count;
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    // THEN
    assert_eq!(
        final_count,
        initial_count + 3,
        "Thread count should have increased by three",
    );
}

/// Spawn a Python process that waits for an "exit_now" command then calls `os._exit(0)`.
/// Returns the seized controller, the pid, and the TCP stream to trigger exit.
fn setup_exit_on_command_fixture() -> (ProcessController, i32, std::net::TcpStream, PythonFixture) {
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r"
import os
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')

data = sock.recv(1024)
if data.strip() == b'exit_now':
    os._exit(0)
"
    );

    let fixture = PythonFixture::spawn_script(&script);
    let pid = fixture.pid();
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept connection");
    wait_for_signal(&mut stream, b"ready\n").expect("Ready signal not received");

    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("Failed to seize threads");

    (controller, pid, stream, fixture)
}

/// Test that `stop_thread` returns promptly when the traced process exits.
#[test]
fn test_stop_thread_returns_when_process_exits() {
    let _serial = test_serial_guard();
    require_ptrace!();

    let (mut controller, pid, mut stream, _fixture) = setup_exit_on_command_fixture();

    stream
        .write_all(b"exit_now\n")
        .expect("Failed to send exit command");

    let start = Instant::now();
    loop {
        match controller.stop_thread(native_tid(pid)) {
            Err(chronon_suspend::Error::ThreadNotFound { .. }) => break,
            Ok(stopped) => {
                let _ = controller.continue_thread(stopped, None);
            }
            Err(err) => panic!("Unexpected stop_thread error while process was exiting: {err}"),
        }

        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stop_thread did not observe process exit promptly"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Test that `drain_events` eventually removes all tracked threads after exit.
#[test]
fn test_drain_events_clears_threads_after_process_exit() {
    let _serial = test_serial_guard();
    require_ptrace!();

    let (mut controller, _pid, mut stream, _fixture) = setup_exit_on_command_fixture();
    assert!(
        !controller
            .enumerate_threads()
            .expect("Expected tracked thread enumeration to succeed")
            .is_empty(),
        "Expected at least one tracked thread"
    );

    stream
        .write_all(b"exit_now\n")
        .expect("Failed to send exit command");

    let start = Instant::now();
    while !controller
        .enumerate_threads()
        .expect("Expected tracked thread enumeration to succeed")
        .is_empty()
        && start.elapsed() < Duration::from_secs(2)
    {
        controller
            .drain_events()
            .expect("drain_events should not fail while process exits");
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        controller
            .enumerate_threads()
            .expect("Expected tracked thread enumeration to succeed")
            .is_empty(),
        "Expected drain_events to clear tracked threads after process exit"
    );
}

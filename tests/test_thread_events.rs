//! Tests for thread event tracking via `PTRACE_TRACECLONE`.
//!
//! These tests verify that new threads are discovered via ptrace clone events
//! rather than polling /proc/[pid]/task.
//!
//! Run with:
//!   `CHRONON_TEST_PYTHON=/path/to/python3` cargo test --test `test_thread_events`
//!
//! Requires ptrace capabilities (`CAP_SYS_PTRACE` or running as root).

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

pub mod common;

use std::io::{Read, Write};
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

/// Wait for a signal while periodically draining ptrace events.
///
/// This is crucial: when Python creates threads, `PTRACE_EVENT_CLONE` fires and
/// stops the parent thread. We must drain events to resume it, otherwise Python
/// can't continue executing to send us signals.
fn wait_for_signal_with_drain(
    stream: &mut std::net::TcpStream,
    expected: &[u8],
    controller: &mut ProcessController,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    stream
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to set nonblocking: {e}"))?;

    let start = Instant::now();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    while start.elapsed() < timeout {
        // Drain any pending ptrace events - this resumes threads stopped by clone events
        if let Err(e) = controller.drain_events() {
            eprintln!("drain_events error (non-fatal): {e}");
        }

        // Try to read from socket
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(format!(
                    "Connection closed. Expected: {:?}, Got: {:?}",
                    String::from_utf8_lossy(expected),
                    String::from_utf8_lossy(&buffer)
                ));
            }
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if buffer.windows(expected.len()).any(|w| w == expected) {
                    return Ok(buffer);
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // No data available, sleep briefly
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("Read error: {e}")),
        }
    }

    Err(format!(
        "Timeout waiting for signal. Expected: {:?}, Got: {:?}",
        String::from_utf8_lossy(expected),
        String::from_utf8_lossy(&buffer)
    ))
}

/// Test that new threads are discovered via `PTRACE_EVENT_CLONE`.
///
/// This test:
/// 1. Spawns a Python process that signals when ready
/// 2. Attaches with `ProcessController` and enables event recording
/// 3. Has the Python process create a new thread
/// 4. Drains events (which processes the clone event and resumes threads)
/// 5. Verifies that `ThreadCreated` event was recorded
#[test]
fn test_thread_creation_via_traceclone() {
    let _serial = test_serial_guard();
    require_ptrace!();

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();

    let script = format!(
        r"
import socket
import threading
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

# Signal ready - main thread exists
sock.sendall(b'ready\n')

# Wait for command to create thread
data = sock.recv(1024)
if data.strip() == b'create_thread':
    def worker():
        tid = threading.get_native_id()
        sock.sendall(f'thread_created:{{tid}}\n'.encode())
        time.sleep(10)

    t = threading.Thread(target=worker)
    t.start()

    # Wait for signal to exit
    sock.recv(1024)
"
    );

    let fixture = PythonFixture::spawn_script(&script);
    let pid = fixture.pid();

    // Accept connection from Python
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept connection");

    // Wait for Python to signal ready (before attaching)
    wait_for_signal(&mut stream, b"ready\n").expect("Failed to receive ready signal");

    // WHEN
    // Attach to the process with event recording
    let mut controller = ProcessController::new(pid);
    let event_queue = controller.enable_event_recording();
    controller
        .seize_all_threads()
        .expect("Failed to seize threads");

    // Record initial thread count
    let initial_thread_count = controller.thread_count();
    assert!(
        initial_thread_count >= 1,
        "Should have at least 1 thread initially"
    );

    // Clear events from seizing
    event_queue.clear();

    // Tell Python to create a new thread
    stream
        .write_all(b"create_thread\n")
        .expect("Failed to send command");

    // Wait for Python to signal the thread was created
    // IMPORTANT: We must drain events while waiting, because the clone event
    // stops the parent thread until we process it
    wait_for_signal_with_drain(
        &mut stream,
        b"thread_created:",
        &mut controller,
        Duration::from_secs(5),
    )
    .expect("Thread creation signal not received");

    // THEN
    // Check that ThreadCreated event was recorded
    let events = event_queue.events();
    let thread_created_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e.kind, chronon_suspend::EventKind::ThreadCreated { .. }))
        .collect();

    assert!(
        !thread_created_events.is_empty(),
        "Expected at least one ThreadCreated event. All events: {events:?}",
    );

    // The new thread should have a parent_tid set
    for event in &thread_created_events {
        if let chronon_suspend::EventKind::ThreadCreated { parent_tid } = &event.kind {
            assert!(
                parent_tid.is_some(),
                "ThreadCreated event should have parent_tid set"
            );
        }
    }

    // Total thread count should have increased
    let final_thread_count = controller.thread_count();
    assert!(
        final_thread_count > initial_thread_count,
        "Thread count should have increased: {initial_thread_count} -> {final_thread_count}",
    );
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
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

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
            time.sleep(10)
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
    let event_queue = controller.enable_event_recording();
    controller
        .seize_all_threads()
        .expect("Failed to seize threads");

    let initial_count = controller.thread_count();
    event_queue.clear();

    // Tell Python to create 3 threads
    stream
        .write_all(b"create_threads\n")
        .expect("Failed to send command");

    // Wait for all threads to be created, draining events continuously
    wait_for_signal_with_drain(
        &mut stream,
        b"all_created\n",
        &mut controller,
        Duration::from_secs(10),
    )
    .expect("All created signal not received");

    // THEN
    let events = event_queue.events();
    let created_count = events
        .iter()
        .filter(|e| matches!(e.kind, chronon_suspend::EventKind::ThreadCreated { .. }))
        .count();

    assert!(
        created_count >= 3,
        "Expected at least 3 ThreadCreated events, got {created_count}. Events: {events:?}",
    );

    let final_count = controller.thread_count();
    assert!(
        final_count >= initial_count + 3,
        "Thread count should have increased by at least 3: {initial_count} -> {final_count}",
    );
}

/// Test that `drain_events` properly resumes both parent and child threads.
#[test]
fn test_threads_resume_after_clone_event() {
    let _serial = test_serial_guard();
    require_ptrace!();

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();

    let script = format!(
        r"
import socket
import threading
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

sock.sendall(b'ready\n')

data = sock.recv(1024)
if data.strip() == b'create_thread':
    def worker():
        # This should execute if the thread was properly resumed
        sock.sendall(b'worker_running\n')
        time.sleep(10)

    t = threading.Thread(target=worker)
    t.start()

    # This should execute if the main thread was properly resumed
    sock.sendall(b'main_continued\n')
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

    stream
        .write_all(b"create_thread\n")
        .expect("Failed to send command");

    // THEN
    // Wait for both signals while draining events
    // Both main thread and worker should continue executing after we drain
    stream.set_nonblocking(true).unwrap();

    let start = Instant::now();
    let timeout = Duration::from_secs(5);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];

    while start.elapsed() < timeout {
        // Drain events to resume threads stopped by clone
        let _ = controller.drain_events();

        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => buffer.extend_from_slice(&chunk[..n]),
            _ => {}
        }

        let output = String::from_utf8_lossy(&buffer);
        if output.contains("worker_running") && output.contains("main_continued") {
            break;
        }

        std::thread::sleep(Duration::from_millis(10));
    }

    let output = String::from_utf8_lossy(&buffer);
    assert!(
        output.contains("worker_running"),
        "Worker thread should have continued. Output: {output}",
    );
    assert!(
        output.contains("main_continued"),
        "Main thread should have continued. Output: {output}",
    );
}

/// Test that `detach_all` completes without hanging when threads are being created.
///
/// This exercises the `detach_all()` CLONE-event handling: if a thread is mid-clone
/// when we interrupt it during detach, we must detach the auto-traced child too.
#[test]
fn test_detach_during_thread_creation() {
    let _serial = test_serial_guard();
    require_ptrace!();

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();

    let script = format!(
        r"
import socket
import threading
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

sock.sendall(b'ready\n')

data = sock.recv(1024)
if data.strip() == b'create_threads':
    threads = []
    for i in range(10):
        def worker(n=i):
            time.sleep(5)
        t = threading.Thread(target=worker)
        t.start()
        threads.append(t)
        # Small delay between thread creations to maximize the chance
        # that a clone event is in-flight when detach happens
        time.sleep(0.01)

    sock.sendall(b'creating_done\n')

    for t in threads:
        t.join()

sock.sendall(b'process_alive\n')
time.sleep(1)
"
    );

    let fixture = PythonFixture::spawn_script(&script);
    let pid = fixture.pid();

    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");

    wait_for_signal(&mut stream, b"ready\n").expect("Ready signal not received");

    // WHEN
    // Attach and start thread creation
    let mut controller = ProcessController::new(pid);
    controller
        .seize_all_threads()
        .expect("Failed to seize threads");

    stream
        .write_all(b"create_threads\n")
        .expect("Failed to send command");

    // Drain a few events so some threads are being created
    std::thread::sleep(Duration::from_millis(50));
    let _ = controller.drain_events();

    // Detach while threads may still be in the process of being created.
    // This must complete without hanging — if a CLONE event arrives during
    // detach, the child must be detached too.
    let detach_start = Instant::now();
    controller
        .detach_all()
        .expect("detach should converge while threads are being created");
    let detach_duration = detach_start.elapsed();

    // THEN
    // Detach should complete quickly (not hang)
    assert!(
        detach_duration < Duration::from_secs(5),
        "detach_all() took too long ({detach_duration:?}), possible hang",
    );

    // The Python process should still be alive after detach
    // Wait for it to signal that it's still running
    stream.set_nonblocking(true).unwrap();
    let start = Instant::now();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];

    while start.elapsed() < Duration::from_secs(10) {
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => buffer.extend_from_slice(&chunk[..n]),
            _ => {}
        }

        let output = String::from_utf8_lossy(&buffer);
        if output.contains("process_alive") {
            break;
        }

        std::thread::sleep(Duration::from_millis(50));
    }

    let output = String::from_utf8_lossy(&buffer);
    assert!(
        output.contains("process_alive"),
        "Python process should still be alive after detach. Output: {output}",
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
        controller.thread_count() >= 1,
        "Expected at least one tracked thread"
    );

    stream
        .write_all(b"exit_now\n")
        .expect("Failed to send exit command");

    let start = Instant::now();
    while !controller.is_process_dead() && start.elapsed() < Duration::from_secs(2) {
        controller
            .drain_events()
            .expect("drain_events should not fail while process exits");
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        controller.is_process_dead(),
        "Expected drain_events to clear tracked threads after process exit"
    );
}

use std::io::Write;

use chronon::{InterpreterResult, UnwinderConfig};

use super::support::*;

#[cfg(target_os = "linux")]
#[test]
fn blocking_python_sampling_reads_sleepers_without_repeated_stops() {
    let script = r"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def first_wait():
    sock.sendall(b'first_wait')
    sock.recv(1)

def second_wait():
    sock.sendall(b'second_wait')
    sock.recv(1)

first_wait()
second_wait()
";
    let (fixture, mut stream) = spawn_ready_python_fixture(script, b"first_wait").unwrap();
    let pid = fixture.pid();
    let schedstat = std::fs::read_to_string(format!("/proc/{pid}/schedstat")).unwrap();
    if schedstat
        .split_ascii_whitespace()
        .nth(2)
        .and_then(|count| count.parse::<u64>().ok())
        .is_none_or(|count| count == 0)
    {
        eprintln!("Skipping quiet reads: scheduler accounting is unavailable");
        return;
    }

    let mut config = UnwinderConfig::default();
    config.profiling.blocking = true;
    config.collect_stats = true;
    let mut unwinder = create_unwinder_with_config_and_retry(pid, config)
        .unwrap()
        .init(chronon::ThreadSelection::MainThread)
        .unwrap();
    let sample = |unwinder: &mut chronon::InitializedPythonUnwinder, expected: &str| {
        let mut found = false;
        unwinder
            .for_each_thread_sample(|sample| {
                assert_eq!(sample.thread_id.as_u64(), pid as u64);
                found = sample.stop_state == chronon_unwind::ThreadStopState::None
                    && sample
                        .frames
                        .iter_all()
                        .any(|frame| frame.func_name() == expected);
                Ok(())
            })
            .unwrap();
        found
    };

    for expected in ["first_wait", "second_wait"] {
        if expected == "second_wait" {
            stream.write_all(b"+").unwrap();
            wait_for_signal(&mut stream, expected.as_bytes()).unwrap();
        }
        // Let attachment and the transition between waits finish before checking
        // repeated samples of the same sleeping thread.
        poll_with_backoff(MAX_TRIES, || {
            let syscall = std::fs::read_to_string(format!("/proc/{pid}/syscall")).ok()?;
            let number = syscall
                .split_ascii_whitespace()
                .next()?
                .parse::<i64>()
                .ok()?;
            if ![libc::SYS_recvfrom, libc::SYS_recvmsg].contains(&number) {
                return None;
            }
            sample(&mut unwinder, expected).then_some(())
        })
        .unwrap_or_else(|| panic!("did not capture {expected} without a stop"));

        for _ in 0..10 {
            let reads = unwinder.get_stats().unwrap().memory_reads;
            assert!(
                sample(&mut unwinder, expected),
                "did not capture {expected} without a stop"
            );
            let reads = unwinder.get_stats().unwrap().memory_reads - reads;
            assert!(
                reads <= 3,
                "saved stack needed {reads} reads; expected only thread/interpreter metadata"
            );
        }
    }
}

#[test]
fn test_get_stats() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b"ready")
sock.recv(16)
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready");
    let config = UnwinderConfig {
        collect_stats: true,
        ..Default::default()
    };
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN
    let _ = unwinder.get_stack_trace();
    let stats = unwinder.get_stats().expect("Should have stats");
    let _ = stream.write_all(b"done");

    // THEN
    assert!(
        stats.total_samples >= 1,
        "total_samples should be at least 1"
    );
}

#[test]
fn test_get_stats_default() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b"ready")
sock.recv(16)
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready");
    let config = UnwinderConfig::default();
    let unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::AllThreads)
        .expect("Failed to init");

    // WHEN
    let _ = unwinder.get_stack_trace();
    let stats_result = unwinder.get_stats();
    let _ = stream.write_all(b"done");

    // THEN
    assert!(
        stats_result.is_err(),
        "get_stats() should return error when collect_stats is disabled"
    );
}

/// Generate a subinterpreter script with a single worker that connects back on the given port.
fn single_subinterp_script(port: u16) -> String {
    let subinterp_code = format!(
        r#"
import socket
import time

def sub_worker():
    def nested_func():
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(('localhost', {port}))
        sock.sendall(b"ready:sub\n")
        time.sleep(10_000)
    nested_func()

sub_worker()
"#
    );
    let escaped_code = escape_for_subinterp(&subinterp_code);
    format!(
        r#"
from concurrent import interpreters
import time
import sys
import socket
import threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def main_worker():
    sock.sendall(b"ready:main\n")
    time.sleep(10_000)

def run_subinterp():
    subinterp = interpreters.create()
    subinterp_code = """{escaped_code}"""
    subinterp.exec(subinterp_code)

sub_thread = threading.Thread(target=run_subinterp)
sub_thread.start()

main_thread = threading.Thread(target=main_worker)
main_thread.start()

main_thread.join()
sub_thread.join()
"#
    )
}

/// Assert that an interpreter in a trace contains at least one of the given function names.
fn assert_interpreter_has_func(interp: &InterpreterResult, func_names: &[&str], label: &str) {
    let has_func = interp
        .threads
        .iter()
        .flat_map(|t| t.stack.iter_all())
        .any(|f| func_names.iter().any(|name| f.func_name() == *name));
    assert!(
        has_func,
        "{label} should have one of {func_names:?} in stack"
    );
}

#[test]
fn test_subinterpreter_stack_trace() {
    if !supports_concurrent_interpreters() {
        eprintln!(
            "Skipping test_subinterpreter_stack_trace: Python lacks concurrent.interpreters module"
        );
        return;
    }

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = single_subinterp_script(port);
    listener.set_nonblocking(false).unwrap();
    let fixture = PythonFixture::spawn_script(&script);
    let (_responses, _streams) = accept_ready_connections(&listener, &["ready:main", "ready:sub"]);

    // WHEN
    let mut config = UnwinderConfig::default();
    config.python.subinterpreters = true;
    let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .unwrap()
        .init(chronon::ThreadSelection::AllThreads)
        .unwrap();
    let trace = unwinder
        .get_stack_trace()
        .expect("Failed to get stack trace");

    // THEN
    assert!(
        !trace.is_empty(),
        "Should have at least one interpreter result"
    );
    let main_interp = trace
        .iter()
        .find(|i| i.interpreter_id == 0)
        .expect("Main interpreter should be present (id=0)");
    let sub_interp = trace
        .iter()
        .find(|i| i.interpreter_id > 0)
        .expect("Subinterpreter should be present");
    assert_interpreter_has_func(main_interp, &["main_worker"], "Main interpreter");
    assert_interpreter_has_func(sub_interp, &["sub_worker", "nested_func"], "Subinterpreter");
}

#[test]
fn main_thread_selection_uses_the_main_interpreter() {
    if !supports_concurrent_interpreters() {
        return;
    }
    let (listener, port) = create_server_socket_ephemeral();
    let fixture = PythonFixture::spawn_script(&single_subinterp_script(port));
    let (_responses, _streams) = accept_ready_connections(&listener, &["ready:main", "ready:sub"]);
    let mut unwinder =
        create_unwinder_with_config_and_retry(fixture.pid(), UnwinderConfig::default())
            .unwrap()
            .init(chronon::ThreadSelection::MainThread)
            .unwrap();
    let trace = unwinder.get_stack_trace().unwrap();
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0].interpreter_id, 0);
    assert_eq!(trace[0].threads.len(), 1);
    #[cfg(target_os = "linux")]
    assert_eq!(trace[0].threads[0].thread_id.as_u64(), fixture.pid() as u64);
}

/// Generate a subinterpreter worker script with two threads connecting back on the given port.
fn threaded_subinterp_worker(port: u16, prefix: &str) -> String {
    format!(
        r#"
import socket
import time
import threading

def worker1():
    def nested_func():
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(('localhost', {port}))
        sock.sendall(b"ready:{prefix}-t1\n")
        time.sleep(10_000)
    nested_func()

def worker2():
    def nested_func():
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(('localhost', {port}))
        sock.sendall(b"ready:{prefix}-t2\n")
        time.sleep(10_000)
    nested_func()

t1 = threading.Thread(target=worker1)
t2 = threading.Thread(target=worker2)
t1.start()
t2.start()
t1.join()
t2.join()
"#
    )
}

/// Generate the main script that spawns two subinterpreters plus a main worker thread.
fn multi_subinterp_script(port: u16) -> String {
    let escaped_code1 = escape_for_subinterp(&threaded_subinterp_worker(port, "sub1"));
    let escaped_code2 = escape_for_subinterp(&threaded_subinterp_worker(port, "sub2"));
    format!(
        r#"
from concurrent import interpreters
import time
import sys
import socket
import threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def main_worker():
    sock.sendall(b"ready:main\n")
    time.sleep(10_000)

def run_subinterp1():
    subinterp = interpreters.create()
    subinterp_code = """{escaped_code1}"""
    subinterp.exec(subinterp_code)

def run_subinterp2():
    subinterp = interpreters.create()
    subinterp_code = """{escaped_code2}"""
    subinterp.exec(subinterp_code)

sub1_thread = threading.Thread(target=run_subinterp1)
sub2_thread = threading.Thread(target=run_subinterp2)
sub1_thread.start()
sub2_thread.start()

main_thread = threading.Thread(target=main_worker)
main_thread.start()

main_thread.join()
sub1_thread.join()
sub2_thread.join()
"#
    )
}

/// Collect all function names across all threads and interpreters in a trace.
fn collect_all_funcnames(trace: &[InterpreterResult]) -> std::collections::HashSet<String> {
    trace
        .iter()
        .flat_map(|i| i.threads.iter())
        .flat_map(|t| t.stack.iter_all())
        .map(|f| f.func_name().to_string())
        .collect()
}

#[test]
fn test_multiple_subinterpreters_with_threads() {
    if !supports_concurrent_interpreters() {
        eprintln!("Skipping test_multiple_subinterpreters_with_threads: Python lacks concurrent.interpreters module");
        return;
    }

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = multi_subinterp_script(port);
    listener.set_nonblocking(false).unwrap();
    let fixture = PythonFixture::spawn_script(&script);
    let (_responses, _streams) = accept_ready_connections(
        &listener,
        &[
            "ready:main",
            "ready:sub1-t1",
            "ready:sub1-t2",
            "ready:sub2-t1",
            "ready:sub2-t2",
        ],
    );

    // WHEN
    let mut config = UnwinderConfig::default();
    config.python.subinterpreters = true;
    let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .unwrap()
        .init(chronon::ThreadSelection::AllThreads)
        .unwrap();
    let trace = unwinder
        .get_stack_trace()
        .expect("Failed to get stack trace");

    // THEN
    let interpreter_ids: std::collections::HashSet<_> =
        trace.iter().map(|i| i.interpreter_id).collect();
    assert!(
        interpreter_ids.contains(&0),
        "Main interpreter should be present"
    );
    assert!(
        interpreter_ids.len() >= 3,
        "Should have at least 3 interpreter IDs (main + 2 subs)"
    );
    let total_threads: usize = trace.iter().map(|i| i.threads.len()).sum();
    assert!(
        total_threads >= 5,
        "Should have at least 5 threads total, got {total_threads}"
    );
    let all_funcnames = collect_all_funcnames(&trace);
    for expected in [
        "main_worker",
        "worker1",
        "worker1.<locals>.nested_func",
        "worker2",
        "worker2.<locals>.nested_func",
    ] {
        assert!(
            all_funcnames.contains(expected),
            "Should find {expected}; got {all_funcnames:?}"
        );
    }
}

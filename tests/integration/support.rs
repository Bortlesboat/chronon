use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use chronon::{
    FrameInfo, FrameList, InitializedPythonUnwinder, InterpreterResult, PythonUnwinder,
    ThreadStatus, UnwinderConfig,
};
use chronon_unwind::ThreadInfo;

pub(crate) use crate::common::{
    accept_with_timeout, create_server_socket_ephemeral, retry_with_backoff,
    spawn_ready_python_fixture, wait_for_signal, wait_for_signals, PythonFixture,
};

#[path = "../common/rust_hybrid_fixture.rs"]
mod rust_hybrid_fixture;
pub(crate) use rust_hybrid_fixture::{LineRange, PythonRustHybridFixture, RustHybridScenario};

pub(crate) const MAX_TRIES: usize = 10;
pub(crate) const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const RETRY_DELAY: Duration = Duration::from_millis(50);
const INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(1);

type TestResult<T = ()> = Result<T, String>;

/// Common Python scripts used in multiple tests
pub(crate) mod scripts {
    /// Script template for sleeper/busy thread status tests.
    /// Use with `.replace("{port}", &port.to_string())` to inject the port.
    pub(crate) const SLEEPER_BUSY: &str = r"
import time, sys, socket, threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def sleeper():
    tid = threading.get_native_id()
    sock.sendall(f'ready:sleeper:{tid}\n'.encode())
    time.sleep(10000)

def busy():
    tid = threading.get_native_id()
    sock.sendall(f'ready:busy:{tid}\n'.encode())
    x = 0
    while True:
        x = x + 1

t1 = threading.Thread(target=sleeper)
t2 = threading.Thread(target=busy)
t1.start()
t2.start()
sock.sendall(b'ready:main\n')
t1.join()
t2.join()
";

    /// Script template for a single process that reports readiness and then sleeps.
    /// Use with `.replace("{port}", &port.to_string())`.
    pub(crate) const READY_AND_SLEEP: &str = r#"
import socket, time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b"ready")
time.sleep(10_000)
"#;
}

/// Poll a condition with exponential backoff until it returns `Some(T)`.
///
/// The closure should return `Some(value)` when the desired condition is met,
/// or `None` to continue polling.
pub(crate) fn poll_with_backoff<T, F>(max_tries: usize, mut f: F) -> Option<T>
where
    F: FnMut() -> Option<T>,
{
    let mut delay = INITIAL_BACKOFF;
    for attempt in 0..max_tries {
        if let Some(val) = f() {
            return Some(val);
        }
        if attempt + 1 == max_tries {
            return None;
        }
        std::thread::sleep(delay);
        delay = std::cmp::min(delay * 2, MAX_BACKOFF);
    }
    None
}

/// Get the Python interpreter path from environment variable (required)
pub(crate) fn python_path() -> String {
    std::env::var("CHRONON_TEST_PYTHON").expect(
        "CHRONON_TEST_PYTHON environment variable must be set to Python 3.13+ interpreter path",
    )
}

/// Check if the Python interpreter supports concurrent.interpreters (Python 3.14+)
pub(crate) fn supports_concurrent_interpreters() -> bool {
    // Some Python launchers enable lazy imports, so a bare `from concurrent
    // import interpreters` can bind a proxy and succeed. Touch an attribute to
    // force the real import and surface the ImportError on interpreters (3.13
    // and earlier) that don't ship the submodule.
    let python = python_path();
    let output = std::process::Command::new(&python)
        .args([
            "-c",
            "from concurrent import interpreters; interpreters.create",
        ])
        .output();
    matches!(output, Ok(o) if o.status.success())
}

/// Check if the Python interpreter supports exception detection (Python 3.15)
/// Exception detection requires the `current_exception` offset in thread state
pub(crate) fn supports_exception_detection() -> bool {
    let python = python_path();
    let output = std::process::Command::new(&python)
        .args([
            "-c",
            "import sys; exit(0 if sys.version_info >= (3, 15) else 1)",
        ])
        .output();
    matches!(output, Ok(o) if o.status.success())
}

/// Create a `PythonUnwinder` with retry logic
fn create_unwinder_with_retry(pid: i32) -> TestResult<PythonUnwinder> {
    retry_with_backoff(MAX_TRIES, || {
        PythonUnwinder::with_config(pid, UnwinderConfig::default())
            .map_err(|e| format!("Failed to create PythonUnwinder: {e}"))
    })
}

/// Create a `PythonUnwinder` with config and retry logic
pub(crate) fn create_unwinder_with_config_and_retry(
    pid: i32,
    config: UnwinderConfig,
) -> TestResult<PythonUnwinder> {
    retry_with_backoff(MAX_TRIES, || {
        PythonUnwinder::with_config(pid, config)
            .map_err(|e| format!("Failed to create PythonUnwinder: {e}"))
    })
}

/// Get stack trace with retry logic (no caching - tests the raw stack reading path)
pub(crate) fn get_stack_trace_with_retry(pid: i32) -> Result<Vec<InterpreterResult>, String> {
    poll_with_backoff(MAX_TRIES, || {
        let unwinder = create_unwinder_with_retry(pid).ok()?;
        let mut unwinder = unwinder.init(chronon::ThreadSelection::AllThreads).ok()?;
        let trace = unwinder.get_stack_trace().ok()?;
        let total_threads: usize = trace.iter().map(|i| i.threads.len()).sum();
        if !trace.is_empty() && total_threads > 0 {
            Some(trace)
        } else {
            None
        }
    })
    .ok_or_else(|| "Failed to get stack trace after retries".to_string())
}

/// Find a frame matching a predicate in the stack trace
pub(crate) fn find_frame_in_trace(
    trace: &[InterpreterResult],
    predicate: impl Fn(&str) -> bool,
) -> bool {
    trace
        .iter()
        .flat_map(|interp| &interp.threads)
        .flat_map(|thread| thread.stack.iter_all())
        .any(|frame| predicate(frame.func_name()))
}

/// Find a thread containing a frame matching a predicate
pub(crate) fn find_thread_with_frame(
    trace: &[InterpreterResult],
    predicate: impl Fn(&str) -> bool,
) -> Option<&ThreadInfo> {
    trace
        .iter()
        .flat_map(|interp| &interp.threads)
        .find(|thread| thread.stack.iter_all().any(|f| predicate(f.func_name())))
}

/// Extract `thread_id` -> status mapping from stack trace
pub(crate) fn get_thread_statuses(trace: &[InterpreterResult]) -> HashMap<u64, ThreadStatus> {
    trace
        .iter()
        .flat_map(|interp| &interp.threads)
        .map(|t| (t.thread_id.as_u64(), t.status))
        .collect()
}

/// Parse sleeper and busy TIDs from response buffer (format: "ready:sleeper:{tid}\n" etc)
pub(crate) fn parse_thread_tids(response: &[u8]) -> (u64, u64) {
    let mut sleeper_tid: Option<u64> = None;
    let mut busy_tid: Option<u64> = None;
    for line in response.split(|&b| b == b'\n') {
        if line.starts_with(b"ready:sleeper:") {
            sleeper_tid = std::str::from_utf8(&line[14..])
                .ok()
                .and_then(|s| s.trim().parse().ok());
        } else if line.starts_with(b"ready:busy:") {
            busy_tid = std::str::from_utf8(&line[11..])
                .ok()
                .and_then(|s| s.trim().parse().ok());
        }
    }
    (
        sleeper_tid.expect("Sleeper TID not found"),
        busy_tid.expect("Busy TID not found"),
    )
}

/// Parse `exception_tid` and `normal_tid` from response (format: "ready:exception:{tid}\n" etc)
pub(crate) fn parse_exception_tids(response: &[u8]) -> (u64, u64) {
    let mut exception_tid: Option<u64> = None;
    let mut normal_tid: Option<u64> = None;
    for line in response.split(|&b| b == b'\n') {
        if line.starts_with(b"ready:exception:") {
            exception_tid = std::str::from_utf8(&line[16..])
                .ok()
                .and_then(|s| s.trim().parse().ok());
        } else if line.starts_with(b"ready:normal:") {
            normal_tid = std::str::from_utf8(&line[13..])
                .ok()
                .and_then(|s| s.trim().parse().ok());
        }
    }
    (
        exception_tid.expect("Exception TID not found"),
        normal_tid.expect("Normal TID not found"),
    )
}

fn get_frame_list_with_retry(
    unwinder: &mut InitializedPythonUnwinder,
    required_funcs: &[&str],
) -> Option<FrameList> {
    poll_with_backoff(MAX_TRIES, || {
        let traces = unwinder.get_stack_trace().ok()?;
        for interp in traces {
            for thread in interp.threads {
                if required_funcs.iter().all(|required| {
                    (&thread.stack)
                        .into_iter()
                        .any(|frame| frame.func_name.as_ref() == *required)
                }) {
                    return Some(thread.stack);
                }
            }
        }
        None
    })
}

/// Get frames with retry until required functions are present
fn get_frames_with_retry(
    unwinder: &mut InitializedPythonUnwinder,
    required_funcs: &[&str],
) -> Option<Vec<FrameInfo>> {
    get_frame_list_with_retry(unwinder, required_funcs)
        .map(|frames| (&frames).into_iter().cloned().collect())
}

/// Sample frames: wait for signal, get frames, send ack
pub(crate) fn sample_frames(
    stream: &mut TcpStream,
    unwinder: &mut InitializedPythonUnwinder,
    wait_signal: &[u8],
    send_ack: &[u8],
    required_funcs: &[&str],
) -> Option<Vec<FrameInfo>> {
    wait_for_signal(stream, wait_signal).ok()?;
    let frames = get_frames_with_retry(unwinder, required_funcs);
    let _ = stream.write_all(send_ack);
    frames
}

pub(crate) fn sample_frame_list(
    stream: &mut TcpStream,
    unwinder: &mut InitializedPythonUnwinder,
    wait_signal: &[u8],
    send_ack: &[u8],
    required_funcs: &[&str],
) -> Option<FrameList> {
    wait_for_signal(stream, wait_signal).ok()?;
    let frames = get_frame_list_with_retry(unwinder, required_funcs);
    let _ = stream.write_all(send_ack);
    frames
}

/// Accept connections on a listener until all expected ready signals are received.
///
/// Each connection reads up to 1024 bytes and checks for any of the `expected` strings.
/// Returns the accumulated set of matched signals and the accepted streams (kept alive
/// so the remote side doesn't get a broken-pipe error).
pub(crate) fn accept_ready_connections<'a>(
    listener: &TcpListener,
    expected: &[&'a str],
) -> (std::collections::HashSet<&'a str>, Vec<TcpStream>) {
    let mut responses = std::collections::HashSet::new();
    let mut streams = Vec::new();
    let start = std::time::Instant::now();
    while responses.len() < expected.len() && start.elapsed() < ACCEPT_TIMEOUT {
        match accept_with_timeout(listener) {
            Ok(mut stream) => {
                stream
                    .set_read_timeout(Some(SHORT_TIMEOUT))
                    .expect("Failed to set timeout");
                let mut buf = [0u8; 1024];
                if let Ok(n) = stream.read(&mut buf) {
                    let data = String::from_utf8_lossy(&buf[..n]).to_string();
                    for exp in expected {
                        if data.contains(exp) {
                            responses.insert(*exp);
                        }
                    }
                }
                streams.push(stream);
            }
            Err(_) => break,
        }
    }
    (responses, streams)
}

/// Read the next newline-delimited message from a stream, buffering partial reads.
fn read_next_message(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> String {
    loop {
        if buffer.contains(&b'\n') {
            break;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).expect("Read failed");
        buffer.extend_from_slice(&chunk[..n]);
    }
    let newline_pos = buffer.iter().position(|&b| b == b'\n').unwrap();
    let msg: Vec<u8> = buffer.drain(..newline_pos).collect();
    buffer.drain(..1);
    String::from_utf8_lossy(&msg).to_string()
}

/// Collect snapshots by reading sync messages and sampling frames at each sync point.
pub(crate) fn collect_sync_snapshots(
    stream: &mut TcpStream,
    unwinder: &mut InitializedPythonUnwinder,
    num_messages: usize,
    map_message_to_funcs: impl Fn(&str) -> Vec<&str>,
) -> HashMap<String, Vec<String>> {
    let mut results: HashMap<String, Vec<String>> = HashMap::new();
    let mut buffer = Vec::new();
    for i in 0..num_messages {
        let msg_str = read_next_message(stream, &mut buffer);
        let required_funcs = map_message_to_funcs(&msg_str);
        let frames = get_frames_with_retry(unwinder, &required_funcs)
            .unwrap_or_else(|| panic!("missing snapshot for {msg_str:?} with {required_funcs:?}"));
        results.insert(
            msg_str,
            frames.iter().map(|f| f.func_name.to_string()).collect(),
        );
        stream.write_all(b"k").expect("Write failed");
        if i < num_messages - 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    results
}

/// Escape Python code for embedding inside triple-quoted strings in a subinterpreter.
pub(crate) fn escape_for_subinterp(code: &str) -> String {
    code.replace('\\', "\\\\").replace('"', "\\\"")
}

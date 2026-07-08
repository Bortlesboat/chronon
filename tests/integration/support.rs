use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use chronon::{
    FrameInfo, InitializedPythonUnwinder, InterpreterResult, PythonUnwinder, ThreadInfo,
    ThreadStatus, UnwinderConfig,
};

#[path = "../common/rust_hybrid_fixture.rs"]
mod rust_hybrid_fixture;
pub use rust_hybrid_fixture::{
    CompiledRustHybridFixture, LineRange, RustHybridScenario, SourceLineMarkers,
};

pub const MAX_TRIES: usize = 10;
pub const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
pub const RETRY_DELAY: Duration = Duration::from_millis(50);
pub const INITIAL_BACKOFF: Duration = Duration::from_millis(50);
pub const MAX_BACKOFF: Duration = Duration::from_secs(1);

pub type TestResult<T = ()> = Result<T, String>;

/// Common Python scripts used in multiple tests
pub mod scripts {
    /// Script template for sleeper/busy thread status tests.
    /// Use with `.replace("{port}", &port.to_string())` to inject the port.
    pub const SLEEPER_BUSY: &str = r"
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
    pub const READY_AND_SLEEP: &str = r#"
import socket, time

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b"ready")
time.sleep(10_000)
"#;
}

/// Retry a fallible operation with exponential backoff.
pub fn retry_with_backoff<T, E, F>(max_tries: usize, mut f: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let mut delay = INITIAL_BACKOFF;
    for attempt in 0..max_tries {
        match f() {
            Ok(val) => return Ok(val),
            Err(e) if attempt + 1 == max_tries => return Err(e),
            Err(_) => {
                std::thread::sleep(delay);
                delay = std::cmp::min(delay * 2, MAX_BACKOFF);
            }
        }
    }
    unreachable!()
}

/// Poll a condition with exponential backoff until it returns `Some(T)`.
///
/// The closure should return `Some(value)` when the desired condition is met,
/// or `None` to continue polling.
pub fn poll_with_backoff<T, F>(max_tries: usize, mut f: F) -> Option<T>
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
pub fn python_path() -> String {
    std::env::var("CHRONON_TEST_PYTHON").expect(
        "CHRONON_TEST_PYTHON environment variable must be set to Python 3.13+ interpreter path",
    )
}

/// Check if the Python interpreter supports concurrent.interpreters (Python 3.14+)
pub fn supports_concurrent_interpreters() -> bool {
    // Python builds can enable lazy imports by default, so a bare `from concurrent
    // import interpreters` binds a proxy and always succeeds. Touch an
    // attribute to force the real import and surface the ImportError on
    // interpreters (3.13 and earlier) that don't ship the submodule.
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
pub fn supports_exception_detection() -> bool {
    let python = python_path();
    let output = std::process::Command::new(&python)
        .args([
            "-c",
            "import sys; exit(0 if sys.version_info >= (3, 15) else 1)",
        ])
        .output();
    matches!(output, Ok(o) if o.status.success())
}

/// Create a server socket bound to an ephemeral port, returns (listener, port)
/// This avoids the race condition of finding an unused port and then rebinding to it
pub fn create_server_socket_ephemeral() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("Failed to bind to ephemeral port");
    let port = listener
        .local_addr()
        .expect("Failed to get local address")
        .port();
    listener
        .set_nonblocking(false)
        .expect("Failed to set blocking mode");
    (listener, port)
}

/// Wait for a client to connect to `listener` within `ACCEPT_TIMEOUT`.
///
/// # Errors
/// Returns an error if no connection arrives before timeout.
pub fn accept_with_timeout(listener: &TcpListener) -> Result<TcpStream, String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to set nonblocking accept: {e}"))?;

    let start = std::time::Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                stream
                    .set_nonblocking(false)
                    .map_err(|e| format!("Failed to set accepted stream blocking mode: {e}"))?;
                let _ = listener.set_nonblocking(false);
                return Ok(stream);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if start.elapsed() >= ACCEPT_TIMEOUT {
                    let _ = listener.set_nonblocking(false);
                    let addr: Option<SocketAddr> = listener.local_addr().ok();
                    return Err(format!(
                        "Timeout waiting for Python process connection after {:?} on {:?}",
                        ACCEPT_TIMEOUT, addr
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = listener.set_nonblocking(false);
                return Err(format!("Failed to accept connection: {e}"));
            }
        }
    }
}

/// Wait for a specific signal from the socket
pub fn wait_for_signal(stream: &mut TcpStream, expected: &[u8]) -> Result<Vec<u8>, String> {
    stream
        .set_read_timeout(Some(SHORT_TIMEOUT))
        .map_err(|e| format!("Failed to set timeout: {e}"))?;

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        if buffer.windows(expected.len()).any(|w| w == expected) {
            return Ok(buffer);
        }

        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(format!(
                    "Connection closed before receiving expected signal. Expected: {:?}, Got: {:?}",
                    String::from_utf8_lossy(expected),
                    String::from_utf8_lossy(&buffer[buffer.len().saturating_sub(200)..])
                ));
            }
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!(
                    "Timeout waiting for signal. Expected: {:?}, Got: {:?}",
                    String::from_utf8_lossy(expected),
                    String::from_utf8_lossy(&buffer[buffer.len().saturating_sub(200)..])
                ));
            }
            Err(e) => return Err(format!("Read error: {e}")),
        }
    }
}

/// Wait for multiple signals from the socket
pub fn wait_for_signals(stream: &mut TcpStream, expected: &[&[u8]]) -> Result<Vec<u8>, String> {
    stream
        .set_read_timeout(Some(SHORT_TIMEOUT))
        .map_err(|e| format!("Failed to set timeout: {e}"))?;

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let all_found = expected
            .iter()
            .all(|sig| buffer.windows(sig.len()).any(|w| w == *sig));
        if all_found {
            return Ok(buffer);
        }

        match stream.read(&mut chunk) {
            Ok(0) => {
                return Err(format!(
                    "Connection closed before receiving all signals. Expected: {:?}, Got: {:?}",
                    expected
                        .iter()
                        .map(|s| String::from_utf8_lossy(s))
                        .collect::<Vec<_>>(),
                    String::from_utf8_lossy(&buffer[buffer.len().saturating_sub(200)..])
                ));
            }
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!(
                    "Timeout waiting for signals. Expected: {:?}, Got: {:?}",
                    expected
                        .iter()
                        .map(|s| String::from_utf8_lossy(s))
                        .collect::<Vec<_>>(),
                    String::from_utf8_lossy(&buffer[buffer.len().saturating_sub(200)..])
                ));
            }
            Err(e) => return Err(format!("Read error: {e}")),
        }
    }
}

/// Spawn a Python fixture from a script template and wait for a readiness signal.
///
/// The template must contain `{port}`, which is replaced with an ephemeral bound port.
/// Returns the fixture and the connected stream.
pub fn spawn_ready_python_fixture(
    script_template: &str,
    ready_signal: &[u8],
) -> Result<(PythonFixture, TcpStream), String> {
    let (listener, port) = create_server_socket_ephemeral();
    let script = script_template.replace("{port}", &port.to_string());
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener)?;
    wait_for_signal(&mut stream, ready_signal)?;
    Ok((fixture, stream))
}

/// Manages a Python subprocess for testing
pub struct PythonFixture {
    child: Child,
    pid: i32,
    _temp_dir: tempfile::TempDir,
    script_path: PathBuf,
}

impl PythonFixture {
    /// Spawn a Python subprocess running the given script (written to temp file)
    pub fn spawn_script(script: &str) -> Self {
        Self::spawn_script_named(script, "test_script.py")
    }

    /// Spawn a Python subprocess running the given script at a deterministic path.
    pub fn spawn_script_named(script: &str, file_name: &str) -> Self {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
        let script_path = temp_dir.path().join(file_name);
        std::fs::write(&script_path, script).expect("Failed to write script to temp file");

        let python = python_path();

        let mut child = Command::new(&python)
            .arg(&script_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("Failed to spawn Python process at '{python}': {e}"));

        // process::id() returns u32 but Unix PIDs are i32; safe for valid PIDs
        let pid = child.id() as i32;

        // Wait for Python to initialize
        std::thread::sleep(Duration::from_millis(100));

        // Check if process is still alive
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child
                    .wait_with_output()
                    .expect("Failed to collect Python fixture output");
                panic!(
                    "Python process exited immediately with status: {status}\nstdout:\n{}\nstderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            Ok(None) => {}
            Err(e) => {
                panic!("Failed to check process status: {e}");
            }
        }

        Self {
            child,
            pid,
            _temp_dir: temp_dir,
            script_path,
        }
    }

    /// Get the process ID
    pub fn pid(&self) -> i32 {
        self.pid
    }

    fn dump_output(&mut self) {
        let mut out = Vec::new();
        if let Some(mut stdout) = self.child.stdout.take() {
            let _ = stdout.read_to_end(&mut out);
        }
        let mut err = Vec::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_end(&mut err);
        }

        if !out.is_empty() {
            eprintln!(
                "Python fixture stdout (pid {}):\n{}",
                self.pid,
                String::from_utf8_lossy(&out)
            );
        }
        if !err.is_empty() {
            eprintln!(
                "Python fixture stderr (pid {}):\n{}",
                self.pid,
                String::from_utf8_lossy(&err)
            );
        }
    }
}

// NOTE: This struct is duplicated in tests/test_api.rs because the two
// test binaries use different `PythonFixture` types with incompatible module structures.
// Keep both copies in sync when modifying fields or method signatures.
pub struct PythonRustHybridFixture {
    python: PythonFixture,
    compiled: CompiledRustHybridFixture,
    py_callback_line: u32,
    module_line: Option<u32>,
}

impl PythonRustHybridFixture {
    pub fn spawn(port: u16, scenario: RustHybridScenario) -> Self {
        let compiled = CompiledRustHybridFixture::build();
        let rendered = compiled.render_script(port, scenario);
        let python = PythonFixture::spawn_script_named(&rendered.script, "rust_hybrid_fixture.py");

        Self {
            python,
            compiled,
            py_callback_line: rendered.py_callback_line,
            module_line: rendered.module_line,
        }
    }

    pub fn pid(&self) -> i32 {
        self.python.pid()
    }

    pub fn library_file_name(&self) -> &str {
        self.compiled.library_file_name()
    }

    pub fn script_path(&self) -> &Path {
        self.python.script_path.as_path()
    }

    pub fn py_callback_line(&self) -> u32 {
        self.py_callback_line
    }

    pub fn module_line(&self) -> Option<u32> {
        self.module_line
    }

    pub fn source_markers(&self) -> SourceLineMarkers {
        self.compiled.source_markers()
    }
}

impl Drop for PythonFixture {
    fn drop(&mut self) {
        let panicking = std::thread::panicking();

        unsafe {
            libc::kill(self.pid, libc::SIGKILL);
        }

        let start = std::time::Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if start.elapsed() < SHORT_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) | Err(_) => {
                    let _ = self.child.wait();
                    break;
                }
            }
        }

        if panicking {
            self.dump_output();
        }
    }
}

/// Create a `PythonUnwinder` with retry logic
pub fn create_unwinder_with_retry(pid: i32) -> TestResult<PythonUnwinder> {
    retry_with_backoff(MAX_TRIES, || {
        PythonUnwinder::new(pid).map_err(|e| format!("Failed to create PythonUnwinder: {e}"))
    })
}

/// Create a `PythonUnwinder` with config and retry logic
pub fn create_unwinder_with_config_and_retry(
    pid: i32,
    config: UnwinderConfig,
) -> TestResult<PythonUnwinder> {
    retry_with_backoff(MAX_TRIES, || {
        PythonUnwinder::with_config(pid, config)
            .map_err(|e| format!("Failed to create PythonUnwinder: {e}"))
    })
}

/// Get stack trace with retry logic (no caching - tests the raw stack reading path)
pub fn get_stack_trace_with_retry(pid: i32) -> Result<Vec<InterpreterResult>, String> {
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
pub fn find_frame_in_trace(trace: &[InterpreterResult], predicate: impl Fn(&str) -> bool) -> bool {
    trace
        .iter()
        .flat_map(|interp| &interp.threads)
        .flat_map(|thread| thread.stack.iter_all())
        .any(|frame| predicate(frame.func_name()))
}

/// Find a thread containing a frame matching a predicate
pub fn find_thread_with_frame(
    trace: &[InterpreterResult],
    predicate: impl Fn(&str) -> bool,
) -> Option<&ThreadInfo> {
    trace
        .iter()
        .flat_map(|interp| &interp.threads)
        .find(|thread| thread.stack.iter_all().any(|f| predicate(f.func_name())))
}

/// Extract `thread_id` -> status mapping from stack trace
pub fn get_thread_statuses(trace: &[InterpreterResult]) -> HashMap<u64, ThreadStatus> {
    trace
        .iter()
        .flat_map(|interp| &interp.threads)
        .map(|t| (t.thread_id.as_u64(), t.status))
        .collect()
}

/// Parse sleeper and busy TIDs from response buffer (format: "ready:sleeper:{tid}\n" etc)
pub fn parse_thread_tids(response: &[u8]) -> (u64, u64) {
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
pub fn parse_exception_tids(response: &[u8]) -> (u64, u64) {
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

/// Get frames with retry until required functions are present
pub fn get_frames_with_retry(
    unwinder: &mut InitializedPythonUnwinder,
    required_funcs: &[&str],
) -> Option<Vec<FrameInfo>> {
    poll_with_backoff(MAX_TRIES, || {
        let traces = unwinder.get_stack_trace().ok()?;
        for interp in &traces {
            for thread in &interp.threads {
                let funcs: std::collections::HashSet<String> = thread
                    .stack
                    .iter()
                    .map(|f| f.func_name.to_string())
                    .collect();
                if required_funcs.iter().all(|f| funcs.iter().any(|s| s == *f)) {
                    return Some(thread.stack.iter().cloned().collect());
                }
            }
        }
        None
    })
}

/// Sample frames: wait for signal, get frames, send ack
pub fn sample_frames(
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

/// Accept connections on a listener until all expected ready signals are received.
///
/// Each connection reads up to 1024 bytes and checks for any of the `expected` strings.
/// Returns the accumulated set of matched signals and the accepted streams (kept alive
/// so the remote side doesn't get a broken-pipe error).
pub fn accept_ready_connections<'a>(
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
pub fn read_next_message(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> String {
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
pub fn collect_sync_snapshots(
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
        let frames = get_frames_with_retry(unwinder, &required_funcs);
        if let Some(frames) = frames {
            results.insert(
                msg_str,
                frames.iter().map(|f| f.func_name.to_string()).collect(),
            );
        }
        stream.write_all(b"k").expect("Write failed");
        if i < num_messages - 1 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    results
}

/// Escape Python code for embedding inside triple-quoted strings in a subinterpreter.
pub fn escape_for_subinterp(code: &str) -> String {
    code.replace('\\', "\\\\").replace('"', "\\\"")
}

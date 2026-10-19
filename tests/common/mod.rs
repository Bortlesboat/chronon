//! Shared test utilities for chronon integration tests.
#![allow(dead_code, unused_imports)]

use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

mod chronon_binary_path;
pub(crate) use chronon_binary_path::chronon_binary_path;
pub(crate) mod chrometrace {
    pub(crate) fn read_chrometrace_trace(
        path: impl AsRef<std::path::Path>,
    ) -> perfetto_protos::trace::Trace {
        chronon_test_support::read_chrometrace_trace(path).expect("read Chrometrace artifact")
    }

    pub(crate) fn assert_chrometrace_trace(path: impl AsRef<std::path::Path>) {
        chronon_test_support::assert_chrometrace_trace(path)
            .expect("validate Chrometrace artifact");
    }
}
pub(crate) fn read_json_file(path: &str) -> serde_json::Value {
    chronon_test_support::read_json_file(path).expect("read JSON artifact")
}

const SHORT_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) const CONTROL_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Allocate an isolated directory for compiled native test fixtures.
pub(crate) fn native_fixture_build_dir() -> tempfile::TempDir {
    #[cfg(target_os = "macos")]
    {
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
        let root = target.join("test-fixtures");
        std::fs::create_dir_all(&root).expect("create native fixture build directory");
        let mut directory = tempfile::Builder::new()
            .prefix("native-")
            .tempdir_in(root)
            .expect("create isolated native fixture directory");
        // syspolicyd reopens Mach-O files after the child exits. Removing them
        // then can crash its scanner. Keep build artifacts until cargo clean.
        directory.disable_cleanup(true);
        directory
    }
    #[cfg(not(target_os = "macos"))]
    tempfile::tempdir().expect("create native fixture directory")
}

/// Retry `f` with exponential delay and return the last error.
///
/// `max_tries` must be greater than zero. The first delay is 50 milliseconds
/// and later delays are limited to one second.
pub(crate) fn retry_with_backoff<T, E, F>(max_tries: usize, mut f: F) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let mut delay = Duration::from_millis(50);
    for attempt in 0..max_tries {
        match f() {
            Ok(value) => return Ok(value),
            Err(error) if attempt + 1 == max_tries => return Err(error),
            Err(_) => {
                std::thread::sleep(delay);
                delay = std::cmp::min(delay * 2, Duration::from_secs(1));
            }
        }
    }
    unreachable!()
}

pub(crate) fn run_chronon(args: &[&str]) -> std::process::Output {
    Command::new(chronon_binary_path())
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to execute chronon")
}

pub(crate) fn combined_output(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Adds bounded waiting to a child process used by integration tests.
pub(crate) trait ChildWaitTimeout {
    /// Wait until the child exits or return `None` after `timeout`.
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>>;
}

impl ChildWaitTimeout for std::process::Child {
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let start = std::time::Instant::now();
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if start.elapsed() >= timeout {
                return Ok(None);
            }
            std::thread::sleep(CONTROL_POLL_INTERVAL);
        }
    }
}

/// Read a complete line from a buffered reader, retrying on `WouldBlock`/`TimedOut`
/// until `timeout` elapses. Panics with `context` on timeout or unexpected I/O error.
///
/// The socket's own read timeout should be set shorter than `timeout` so that
/// `read_line` returns `WouldBlock`/`TimedOut` periodically, giving us a chance
/// to check the wall-clock deadline.
pub(crate) fn read_line_with_timeout<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut String,
    timeout: Duration,
    context: &str,
) {
    let start = std::time::Instant::now();
    let mut bytes = Vec::new();
    loop {
        // A timeout may follow a partial read, including half a UTF-8 character.
        // Retain those bytes and decode only after the full reply arrives.
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => {
                // EOF: the other end closed the connection.
                panic!("{context}: unexpected EOF while waiting for reply");
            }
            Ok(_) => {
                *buf = String::from_utf8(bytes)
                    .unwrap_or_else(|err| panic!("{context}: invalid UTF-8 reply: {err}"));
                return;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if start.elapsed() >= timeout {
                    panic!("{context}: timed out waiting for reply: {err}");
                }
            }
            Err(err) => panic!("{context}: failed to read reply: {err}"),
        }
        std::thread::sleep(CONTROL_POLL_INTERVAL);
    }
}

pub(crate) fn wait_for_path(path: &std::path::Path, timeout: Duration, context: &str) {
    let start = std::time::Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < timeout,
            "{context}: timed out waiting for path {}",
            path.display()
        );
        std::thread::sleep(CONTROL_POLL_INTERVAL);
    }
}

/// Connect to a Unix domain socket at `path`, retrying past `ECONNREFUSED`
/// and `ENOENT` until `timeout`. Covers the window between `bind()` creating
/// the socket file and Chronon's control-channel constructor calling `listen()`.
/// `wait_for_path` alone misses this window under load. Other connection errors
/// panic immediately.
#[cfg(unix)]
pub(crate) fn connect_unix_with_retry(
    path: &std::path::Path,
    timeout: Duration,
    context: &str,
) -> std::os::unix::net::UnixStream {
    let start = std::time::Instant::now();
    loop {
        if path.exists() {
            match std::os::unix::net::UnixStream::connect(path) {
                Ok(stream) => return stream,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
                Err(err) => panic!("{context}: failed to connect to {}: {err}", path.display()),
            }
        }
        assert!(
            start.elapsed() < timeout,
            "{context}: timed out waiting for Unix socket at {} to accept connections",
            path.display()
        );
        std::thread::sleep(CONTROL_POLL_INTERVAL);
    }
}

/// Return the test interpreter path from `CHRONON_TEST_PYTHON`.
///
/// # Panics
///
/// Panics when the variable is not set.
pub(crate) fn python_path() -> String {
    std::env::var("CHRONON_TEST_PYTHON").expect(
        "CHRONON_TEST_PYTHON environment variable must be set to Python 3.12+ interpreter path",
    )
}

#[must_use]
/// # Panics
/// Panics if binding to an ephemeral port fails.
pub(crate) fn create_server_socket_ephemeral() -> (TcpListener, u16) {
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
pub(crate) fn accept_with_timeout(listener: &TcpListener) -> Result<TcpStream, String> {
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

/// # Errors
/// Returns an error if the expected signal is not received within the timeout.
pub(crate) fn wait_for_signal(stream: &mut TcpStream, expected: &[u8]) -> Result<Vec<u8>, String> {
    wait_for_signals(stream, &[expected])
}

/// Spawn a Python fixture from a `{port}` script template and wait until ready.
pub(crate) fn spawn_ready_python_fixture(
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

/// # Errors
/// Returns an error if not all expected signals are received within the timeout.
pub(crate) fn wait_for_signals(
    stream: &mut TcpStream,
    expected: &[&[u8]],
) -> Result<Vec<u8>, String> {
    stream
        .set_read_timeout(Some(SHORT_TIMEOUT))
        .map_err(|e| format!("Failed to set timeout: {e}"))?;

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        if expected
            .iter()
            .all(|signal| buffer.windows(signal.len()).any(|window| window == *signal))
        {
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
                    String::from_utf8_lossy(&buffer[buffer.len().saturating_sub(200)..]),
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
                    String::from_utf8_lossy(&buffer[buffer.len().saturating_sub(200)..]),
                ));
            }
            Err(e) => return Err(format!("Read error: {e}")),
        }
    }
}

#[must_use]
fn socket_ready_script(port: u16, sleep_secs: u64) -> String {
    format!(
        r"
import socket, time
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))
sock.sendall(b'ready\n')
time.sleep({sleep_secs})
# Keep the target alive until the test closes its socket.
sock.recv(1)
"
    )
}

/// # Panics
/// Panics if setting up the Python fixture or socket connection fails.
#[must_use]
pub(crate) fn setup_python_with_socket(sleep_secs: u64) -> (PythonFixture, TcpStream) {
    let (listener, port) = create_server_socket_ephemeral();
    let script = socket_ready_script(port, sleep_secs);
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Accept failed");
    wait_for_signal(&mut stream, b"ready").expect("Signal failed");
    (fixture, stream)
}

/// Owns a temporary Python script and its child process.
///
/// Drop kills and reaps the child. Captured output is printed when drop runs
/// during a panic.
pub(crate) struct PythonFixture {
    child: Child,
    pid: i32,
    _temp_dir: tempfile::TempDir,
    pub(crate) script_path: std::path::PathBuf,
}

impl PythonFixture {
    #[must_use]
    /// # Panics
    /// Panics if the Python process cannot be spawned.
    pub(crate) fn spawn_script(script: &str) -> Self {
        Self::spawn_script_named(script, "test_script.py")
    }

    #[must_use]
    /// # Panics
    /// Panics if the Python process cannot be spawned.
    pub(crate) fn spawn_script_named(script: &str, file_name: &str) -> Self {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
        let script_path = temp_dir.path().join(file_name);
        std::fs::write(&script_path, script).expect("Failed to write script");

        let python = python_path();
        let mut child = Command::new(&python)
            .arg(&script_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("Failed to spawn Python at '{python}': {e}"));
        let pid = child.id() as i32;

        std::thread::sleep(Duration::from_millis(50));

        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child
                    .wait_with_output()
                    .expect("Failed to collect Python fixture output");
                panic!(
                    "Python process {} exited immediately with status: {status}\nstdout:\n{}\nstderr:\n{}",
                    script_path.display(),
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

    #[must_use]
    pub(crate) fn pid(&self) -> i32 {
        self.pid
    }

    pub(crate) fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill()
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
                "Python fixture stdout (pid {}, script {}):\n{}",
                self.pid,
                self.script_path.display(),
                String::from_utf8_lossy(&out)
            );
        }
        if !err.is_empty() {
            eprintln!(
                "Python fixture stderr (pid {}, script {}):\n{}",
                self.pid,
                self.script_path.display(),
                String::from_utf8_lossy(&err)
            );
        }
    }
}

impl Drop for PythonFixture {
    fn drop(&mut self) {
        let panicking = std::thread::panicking();

        let _ = self.kill();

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

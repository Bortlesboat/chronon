"""Pytest configuration and fixtures for chronon tests."""

import contextlib
import functools
import os
import shutil
import socket
import subprocess
import sys
import sysconfig
import tempfile
import textwrap
import time
from collections.abc import Callable, Generator, Iterator
from pathlib import Path
from typing import (
    Any,
    Literal,
    NamedTuple,
    NewType,
    Protocol,
)

import pytest

from chronon import profile_process
from chronon.types import FrameSnapshot, Profiler, SamplingMode, ThreadSnapshot

SHORT_TIMEOUT = 10.0
FIFO_TIMEOUT = SHORT_TIMEOUT
REPO_ROOT = Path(__file__).resolve().parents[2]
ThreadId = NewType("ThreadId", int)
type ThreadSample = list[ThreadSnapshot]
type FramePredicate = Callable[[FrameSnapshot], bool]
type SamplePredicate = Callable[[ThreadSample], bool]
type ScriptFactory = Callable[[str], Path]
type ServerSocketFixture = tuple[socket.socket, int]
type AnyPopen = subprocess.Popen[Any]
type TextPopen = subprocess.Popen[str]
type BinaryPopen = subprocess.Popen[bytes]
type PopenArgs = list[str]


class SupportsSample(Protocol):
    def sample(self) -> ThreadSample: ...


def _is_permission_like_attach_error(message: str) -> bool:
    lowered = message.lower()
    return (
        "permission denied" in lowered
        or "does not have permission" in lowered
        or "blocked ptrace" in lowered
    )


def _probe_attach_permission(
    action: Callable[[int], object],
    timeout: float = 2.0,
) -> str | None:
    """Probe whether *action(pid)* succeeds on a child process.

    Returns ``None`` on success, or the ``PermissionError`` message on failure.
    Retries transient ``RuntimeError`` / ``ValueError`` until *timeout*.
    """
    probe = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import time; time.sleep(30)",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                action(probe.pid)
                return None
            except PermissionError as exc:
                return str(exc)
            except (RuntimeError, ValueError) as exc:
                if _is_permission_like_attach_error(str(exc)):
                    return str(exc)
                time.sleep(0.05)
        return None
    finally:
        _cleanup_process(probe)


@functools.lru_cache(maxsize=1)
def _child_attach_permission_error() -> str | None:
    """Probe whether the current test process can ptrace-attach to its own child."""
    return _probe_attach_permission(lambda pid: Profiler(pid, blocking=True))


def require_child_attach_permissions() -> None:
    """Skip tests when ptrace attach to child processes is unavailable."""
    error = _child_attach_permission_error()
    if error is not None:
        pytest.skip(
            f"Cannot ptrace-attach to child processes in this environment: {error}"
        )


@functools.lru_cache(maxsize=1)
def _native_attach_permission_error() -> str | None:
    """Probe whether native (ptrace-based) profiling works on a child process."""

    def _try_native_sample(pid: int) -> None:
        profiler = Profiler(pid, native=True)
        profiler.sample()

    return _probe_attach_permission(_try_native_sample)


def require_native_attach_permissions() -> None:
    """Skip tests when native (ptrace) profiling of child processes is unavailable."""
    error = _native_attach_permission_error()
    if error is not None:
        pytest.skip(
            f"Cannot ptrace-attach with native mode in this environment: {error}"
        )


def profile_process_blocking(
    pid: int,
    output_path: str,
    *,
    duration_secs: float = 5.0,
    sample_interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    retries: int = 0,
) -> int:
    """Run profile_process synchronously and return sample_count.

    Retries the profiling operation up to ``retries`` times on transient
    sampling failures (e.g. target process between frame setup/teardown).
    """
    last_error: RuntimeError | None = None
    for _attempt in range(1 + retries):
        try:
            job = profile_process(
                pid,
                output_path,
                duration_secs=duration_secs,
                sample_interval_us=sample_interval_us,
                mode=mode,
                native=native,
                blocking=blocking,
                opcodes=opcodes,
            )
            result = job.wait(timeout=duration_secs + 10.0)
            return int(result.sample_count)
        except RuntimeError as exc:
            if "sampling failed" not in str(exc):
                raise
            last_error = exc
            time.sleep(0.1)
    if last_error is not None:
        raise last_error
    raise RuntimeError("sampling failed without raising a retryable RuntimeError")


class SubprocessInfo(NamedTuple):
    """Information about a test subprocess."""

    process: AnyPopen
    sock: socket.socket | None = None
    fifo: Path | None = None


class RustHybridFixturePaths(NamedTuple):
    """Paths for the shared Python/Rust hybrid test fixture."""

    script: Path
    lib_path: Path
    source_path: Path
    py_callback_line: int
    module_line: int | None
    rust_entry_line: int
    rust_middle_line: int
    rust_leaf_line_range: tuple[int, int]
    rust_native_leaf_line_range: tuple[int, int]


def find_thread_with_function(
    sample: ThreadSample, func_name: str
) -> ThreadSnapshot | None:
    """Find a thread containing a frame with the given function name."""
    for thread in sample:
        for frame in thread.frames:
            if frame.function == func_name:
                return thread
    return None


def find_thread_with_frame(
    sample: ThreadSample, predicate: FramePredicate
) -> ThreadSnapshot | None:
    """Find a thread containing a frame matching predicate."""
    for thread in sample:
        for frame in thread.frames:
            if predicate(frame):
                return thread
    return None


def find_frame(
    thread: ThreadSnapshot, predicate: FramePredicate
) -> FrameSnapshot | None:
    """Find a frame matching predicate in a thread."""
    for frame in thread.frames:
        if predicate(frame):
            return frame
    return None


def get_function_names(thread: ThreadSnapshot) -> list[str]:
    """Extract function names from a thread's frames."""
    return [frame.function for frame in thread.frames]


def get_thread_by_id(
    sample: ThreadSample, thread_id: ThreadId | int
) -> ThreadSnapshot | None:
    """Find a thread by its native thread ID."""
    for thread in sample:
        if thread.id == thread_id:
            return thread
    return None


def get_thread_statuses(sample: ThreadSample) -> dict[ThreadId, ThreadSnapshot]:
    """Extract thread_id -> thread mapping from sample."""
    return {ThreadId(t.id): t for t in sample}


def assert_frame_matches(
    frame: FrameSnapshot,
    *,
    funcname: str | None = None,
    lineno: int | None = None,
    lineno_range: tuple[int, int] | None = None,
    filename_endswith: str | None = None,
    is_native: bool | None = None,
) -> None:
    """Assert that a frame matches expected values."""
    if funcname is not None:
        assert frame.function == funcname
    if lineno is not None:
        assert frame.line == lineno
    if lineno_range is not None:
        min_line, max_line = lineno_range
        assert min_line <= frame.line <= max_line
    if filename_endswith is not None:
        assert frame.file.endswith(filename_endswith)
    if is_native is not None:
        assert frame.is_native == is_native


def assert_function_order(
    thread: ThreadSnapshot, expected_functions: list[str]
) -> None:
    """Assert that functions appear in the expected order (top to bottom)."""
    func_names = get_function_names(thread)
    n = len(expected_functions)
    assert func_names[:n] == expected_functions


def _find_unused_port() -> int:
    """Find an unused port for socket communication.

    Note: There's an inherent race condition here - another process could
    bind to this port between when we close the socket and when the caller
    uses it. This is acceptable for tests but keep binding attempts short.

    Returns:
        An ephemeral port number that was available at the time of the call.
    """
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _cleanup_process(proc: AnyPopen, timeout: float = SHORT_TIMEOUT) -> None:
    """Terminate a process gracefully, escalating to kill if needed.

    First checks if the process is already dead. If not, sends SIGTERM
    and waits. If the process doesn't exit within timeout, sends SIGKILL.

    Args:
        proc: The subprocess to terminate
        timeout: Time to wait for graceful termination before force-killing

    Note:
        This function suppresses all exceptions to ensure cleanup completes.
        After returning, the process should be considered terminated, though
        it may still be in zombie state if SIGKILL also failed.
    """
    if proc.poll() is not None:
        # Process already exited
        return

    try:
        proc.terminate()
    except OSError:
        # Process may have exited between poll() and terminate()
        return

    try:
        proc.wait(timeout=timeout)
        return
    except subprocess.TimeoutExpired:
        pass

    # Escalate to SIGKILL
    try:
        proc.kill()
    except OSError:
        # Process may have finally exited
        return

    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        # At this point we've done all we can
        pass


def _cleanup_sockets(*sockets: socket.socket | None) -> None:
    """Safely close multiple sockets, ignoring errors.

    Args:
        *sockets: Variable number of socket objects to close. None values
                  are silently ignored.

    Note:
        All OSError exceptions during close are suppressed to ensure
        all sockets are attempted to be closed even if some fail.
    """
    for sock in sockets:
        if sock is not None:
            try:
                sock.close()
            except OSError:
                pass


def _create_server_socket(port: int, backlog: int = 1) -> socket.socket:
    """Create and configure a server socket for test communication.

    Args:
        port: Port number to bind to (typically from _find_unused_port)
        backlog: Maximum number of queued connections (default 1)

    Returns:
        A configured server socket ready to accept connections

    Raises:
        OSError: If socket creation, binding, or listen fails

    Note:
        Socket has SO_REUSEADDR enabled and timeout set to SHORT_TIMEOUT.
        If an error occurs, the socket is cleaned up before re-raising.
    """
    server_socket = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        server_socket.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        server_socket.bind(("127.0.0.1", port))
        server_socket.settimeout(SHORT_TIMEOUT)
        server_socket.listen(backlog)
        return server_socket
    except Exception:
        # Clean up socket on any error
        _cleanup_sockets(server_socket)
        raise


def _wait_for_signal(
    sock: socket.socket, expected: bytes, timeout: float = SHORT_TIMEOUT
) -> bytes:
    """Wait for a specific signal from the socket.

    Args:
        sock: Socket to read from
        expected: Byte string to wait for (e.g., b"ready")
        timeout: Maximum time to wait in seconds

    Returns:
        The complete buffer received (including the expected signal)

    Raises:
        RuntimeError: If connection closes or timeout occurs before signal

    Note:
        Reads in 4096-byte chunks. Error messages include last 200 bytes
        of received data for debugging. Socket timeout is set for the
        duration of this call.
    """
    sock.settimeout(timeout)
    buffer = b""
    while expected not in buffer:
        try:
            chunk = sock.recv(4096)
            if not chunk:
                raise RuntimeError(
                    f"Connection closed before receiving signal. "
                    f"Expected: {expected!r}, Got: {buffer[-200:]!r}"
                )
            buffer += chunk
        except TimeoutError:
            raise RuntimeError(
                f"Timeout waiting for signal. "
                f"Expected: {expected!r}, Got: {buffer[-200:]!r}"
            ) from None
    return buffer


def _wait_for_signals(
    sock: socket.socket,
    expected_signals: list[bytes],
    timeout: float = SHORT_TIMEOUT,
) -> bytes:
    """Wait for multiple signals from the socket.

    Args:
        sock: Socket to read from
        expected_signals: List of byte strings to wait for (e.g., [b"ready", b"working"])
        timeout: Maximum time to wait in seconds

    Returns:
        The complete buffer received (including all expected signals)

    Raises:
        RuntimeError: If connection closes or timeout occurs before all signals

    Note:
        All signals must appear in the buffer (order doesn't matter).
        Reads in 4096-byte chunks. Error messages include last 200 bytes
        of received data for debugging.
    """
    sock.settimeout(timeout)
    buffer = b""
    while not all(sig in buffer for sig in expected_signals):
        try:
            chunk = sock.recv(4096)
            if not chunk:
                raise RuntimeError(
                    f"Connection closed before receiving all signals. "
                    f"Expected: {expected_signals!r}, Got: {buffer[-200:]!r}"
                )
            buffer += chunk
        except TimeoutError:
            raise RuntimeError(
                f"Timeout waiting for signals. "
                f"Expected: {expected_signals!r}, Got: {buffer[-200:]!r}"
            ) from None
    return buffer


def _parse_thread_id(buffer: bytes, prefix: bytes) -> ThreadId:
    """Parse thread ID from buffer with format 'prefix:tid\\n'.

    Args:
        buffer: Byte buffer containing the thread ID line
        prefix: Expected prefix before the thread ID (e.g., b"tid:")

    Returns:
        The parsed thread ID as an integer

    Raises:
        ValueError: If prefix not found or thread ID cannot be parsed

    Example:
        buffer = b"tid:12345\\nother data"
        tid = _parse_thread_id(buffer, b"tid:")  # Returns 12345
    """
    for line in buffer.split(b"\n"):
        if line.startswith(prefix):
            tid_str = line[len(prefix) :].strip()
            try:
                return ThreadId(int(tid_str))
            except ValueError as e:
                raise ValueError(
                    f"Cannot parse thread ID from {tid_str!r} "
                    f"(prefix: {prefix!r}, line: {line!r})"
                ) from e
    raise ValueError(f"Thread ID with prefix {prefix!r} not found in {buffer!r}")


@contextlib.contextmanager
def spawn_child_process(
    python: str,
    test_file: str | Path,
    tmpdir: Path,
) -> Generator[TextPopen, None, None]:
    """Spawn a child process and wait for it to signal readiness via FIFO.

    The child writes "ready" to the FIFO when it's in the desired state.

    Args:
        python: Path to Python interpreter
        test_file: Path to test script (should accept FIFO path as argv[1])
        tmpdir: Directory to create FIFO in

    Yields:
        The subprocess.Popen object

    Raises:
        RuntimeError: If child doesn't signal readiness within FIFO_TIMEOUT
        AssertionError: If child sends unexpected signal

    Note:
        FIFO and process are guaranteed to be cleaned up even on errors.
        FIFO read is protected by a timeout using a background thread.
    """
    import threading

    fifo = tmpdir / "the_fifo"
    fifo_created = False
    process: TextPopen | None = None

    try:
        os.mkfifo(fifo)
        fifo_created = True

        process = subprocess.Popen(
            [python, str(test_file), str(fifo)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

        # Read from FIFO with timeout protection using a thread
        response_holder: list[str | None] = [None]
        error_holder: list[Exception | None] = [None]

        def read_fifo() -> None:
            try:
                with open(fifo, "r") as fifo_file:
                    response_holder[0] = fifo_file.read()
            except Exception as e:  # noqa: BLE001
                error_holder[0] = e

        read_thread = threading.Thread(target=read_fifo, daemon=True)
        read_thread.start()
        read_thread.join(timeout=FIFO_TIMEOUT)

        if read_thread.is_alive():
            # Timeout - thread is still blocked on FIFO read
            raise RuntimeError(
                f"Child process did not write to FIFO within {FIFO_TIMEOUT}s. "
                f"Process may be hung or crashed."
            )

        if error_holder[0]:
            raise RuntimeError(f"Error reading from FIFO: {error_holder[0]}")

        response = response_holder[0]
        assert response == "ready", f"Expected 'ready', got {response!r}"

        yield process
    finally:
        # Clean up FIFO first (before killing process to avoid deadlock)
        if fifo_created:
            try:
                if fifo.exists():
                    os.remove(fifo)
            except OSError:
                pass

        # Then clean up process
        if process is not None:
            _cleanup_process(process)


@contextlib.contextmanager
def spawn_test_subprocess(
    script: str,
    wait_for_working: bool = False,
) -> Generator[SubprocessInfo, None, None]:
    """Create a test subprocess with socket synchronization.

    The script is injected with socket connection code.

    Args:
        script: Python code to execute. If wait_for_working is True,
                script should send b"working" after starting work.
        wait_for_working: If True, wait for both "ready" and "working" signals.

    Yields:
        SubprocessInfo with process and socket

    Raises:
        RuntimeError: If subprocess doesn't connect or signal within timeout
        socket.timeout: If socket operations timeout

    Note:
        All resources (sockets, process) are guaranteed to be cleaned up,
        even if errors occur during setup or execution. The server socket
        is closed immediately after accept() to free the port.
    """
    require_child_attach_permissions()

    port = _find_unused_port()

    socket_code = f"""
import socket
_test_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
_test_sock.connect(('localhost', {port}))
_test_sock.sendall(b"ready")
"""
    full_script = socket_code + script

    server_socket: socket.socket | None = None
    proc: BinaryPopen | None = None
    client_socket: socket.socket | None = None

    try:
        server_socket = _create_server_socket(port)

        proc = subprocess.Popen(
            [sys.executable, "-c", full_script],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        client_socket, _ = server_socket.accept()

        # Close server socket immediately after accepting connection
        # to free the port and prevent resource leaks
        _cleanup_sockets(server_socket)
        server_socket = None

        if wait_for_working:
            _wait_for_signals(client_socket, [b"ready", b"working"])
        else:
            _wait_for_signal(client_socket, b"ready")

        yield SubprocessInfo(proc, client_socket)
    finally:
        _cleanup_sockets(client_socket, server_socket)
        if proc is not None:
            _cleanup_process(proc)


@contextlib.contextmanager
def managed_subprocess(args: PopenArgs, **kwargs: Any) -> Iterator[AnyPopen]:
    """Context manager for subprocess lifecycle management.

    Args:
        args: Command and arguments to pass to subprocess.Popen
        **kwargs: Additional keyword arguments for subprocess.Popen

    Yields:
        The subprocess.Popen object

    Note:
        The process is guaranteed to be terminated (SIGTERM then SIGKILL)
        when the context exits, even if an exception occurs.
    """
    require_child_attach_permissions()

    proc = subprocess.Popen(args, **kwargs)
    try:
        yield proc
    finally:
        _cleanup_process(proc)


def busy_retry(timeout: float = SHORT_TIMEOUT) -> Iterator[None]:
    """Yield repeatedly until timeout (no sleeps).

    Usage:
        for _ in busy_retry(timeout):
            if condition():
                break
        else:
            raise RuntimeError("Condition not met")
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        yield


@pytest.fixture
def server_socket() -> Generator[ServerSocketFixture, None, None]:
    """Create a server socket bound to an ephemeral port.

    Yields:
        Tuple of (socket, port) where socket is a listening server socket
        and port is the bound port number.

    Note:
        Socket is guaranteed to be cleaned up after the test, even on errors.
        Port may be reused by the OS immediately after socket is closed.
    """
    port = _find_unused_port()
    sock: socket.socket | None = None
    try:
        sock = _create_server_socket(port)
        yield sock, port
    finally:
        _cleanup_sockets(sock)


@pytest.fixture
def temp_script(tmp_path: Path) -> ScriptFactory:
    """Factory fixture to create temporary Python scripts.

    Returns:
        A callable that takes script content and returns the script path.
        The content is automatically dedented using textwrap.dedent.

    Example:
        def test_example(temp_script):
            script = temp_script('''
                import sys
                print("hello")
            ''')
            # script is a Path object pointing to the created file
    """

    def _make_script(content: str) -> Path:
        script_path = tmp_path / "test_script.py"
        script_path.write_text(textwrap.dedent(content))
        return script_path

    return _make_script


@pytest.fixture
def fifo_script(tmp_path: Path) -> ScriptFactory:
    """Factory fixture to create test scripts that use FIFO synchronization.

    The script should accept the FIFO path as sys.argv[1] and write "ready"
    to it when in the desired state.

    Returns:
        A callable that takes script content and returns the script path.
        The content is automatically dedented using textwrap.dedent.

    Example:
        def test_example(fifo_script):
            script = fifo_script('''
                import sys
                with open(sys.argv[1], 'w') as f:
                    f.write('ready')
                # do test work here
            ''')
            # Use with spawn_child_process()

    Note:
        Scripts must write exactly "ready" to the FIFO to signal readiness.
        Use with spawn_child_process() context manager.
    """

    def _make_script(content: str) -> Path:
        script_path = tmp_path / "test_fifo_script.py"
        # Don't add any prefix - let the user write the full script
        script_path.write_text(textwrap.dedent(content))
        return script_path

    return _make_script


def count_threads_at(sample: ThreadSample, funcname: str, lineno: int) -> int:
    """Count threads where *funcname* is executing at *lineno*."""

    def pred(frame: FrameSnapshot) -> bool:
        return frame.function == funcname and frame.line == lineno

    return sum(find_frame(t, pred) is not None for t in sample)


def retry_sample(
    profiler: SupportsSample,
    predicate: SamplePredicate,
    timeout: float = SHORT_TIMEOUT,
) -> ThreadSample:
    """Retry sampling until predicate is satisfied using busy loop.

    Args:
        profiler: Profiler instance
        predicate: Function that takes sample and returns bool
        timeout: Maximum time to retry

    Returns:
        The sample that satisfied the predicate

    Raises:
        RuntimeError: If predicate not satisfied within timeout
    """
    last_sample: ThreadSample | None = None
    last_error: Exception | None = None
    for _ in busy_retry(timeout):
        try:
            sample = profiler.sample()
            last_sample = sample
            if predicate(sample):
                return sample
        except Exception as e:  # noqa: BLE001
            last_error = e

    msg = f"Predicate not satisfied after {timeout}s"
    if last_error:
        msg += f". Last error: {last_error}"
    if last_sample:
        msg += f". Last sample had {len(last_sample)} threads"
    raise RuntimeError(msg)


def _marker_line(text: str, marker: str) -> int:
    for lineno, line in enumerate(text.splitlines(), start=1):
        if marker in line:
            return lineno
    raise AssertionError(f"Expected marker {marker!r} not found in fixture text")


def native_fixture_build_dir(temporary: Path) -> Path:
    """Keep macOS native build artifacts available until cargo clean."""
    if sys.platform != "darwin":
        return temporary
    target = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
    root = target / "test-fixtures"
    root.mkdir(parents=True, exist_ok=True)
    # syspolicyd can reopen these images after their process has exited.
    directory = Path(tempfile.mkdtemp(prefix="native-", dir=root))
    directory.chmod(0o755)  # Allow workspace scans after tests run under sudo.
    return directory


def build_native_sleep_fixture(tmp_path: Path) -> Path:
    """Build an inspectable native target, avoiding SIP-protected macOS sleep."""
    if sys.platform != "darwin":
        sleep = shutil.which("sleep")
        assert sleep is not None, "sleep is required for native process tests"
        return Path(sleep)
    cc = shutil.which("cc")
    if cc is None:
        pytest.skip("cc is required for native process tests")
    tmp_path = native_fixture_build_dir(tmp_path)
    binary = tmp_path / "native_sleep"
    subprocess.run(
        [cc, "-x", "c", "-o", str(binary), "-"],
        input="#include <unistd.h>\nint main(void) { sleep(30); return 0; }\n",
        text=True,
        capture_output=True,
        check=True,
    )
    return binary


def build_rust_hybrid_fixture(
    tmp_path: Path,
    port: int,
    scenario: Literal["single_thread", "mixed_threads"] = "single_thread",
) -> RustHybridFixturePaths:
    """Compile the shared Rust hybrid fixture and render a Python driver script."""
    rustc = shutil.which("rustc")
    if rustc is None:
        pytest.skip("rustc is required for hybrid Python/Rust integration tests")
    assert rustc is not None

    fixture_dir = REPO_ROOT / "tests" / "fixtures" / "rust_hybrid_ctypes"
    source_path = fixture_dir / "lib.rs"
    module_source_path = fixture_dir / "module.c"
    driver_template_path = fixture_dir / "driver.py.tmpl"

    tmp_path = native_fixture_build_dir(tmp_path)
    suffix = ".dylib" if sys.platform == "darwin" else ".so"
    lib_path = tmp_path / f"libchronon_rust_hybrid_fixture{suffix}"
    compile_result = subprocess.run(
        [
            rustc,
            "--crate-type",
            "cdylib",
            "--edition",
            "2021",
            "-g",
            "-C",
            "opt-level=0",
            "-o",
            str(lib_path),
            str(source_path),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if compile_result.returncode != 0:
        raise AssertionError(
            "Rust hybrid fixture compilation failed:\n"
            f"stdout: {compile_result.stdout}\n"
            f"stderr: {compile_result.stderr}"
        )

    extension_suffix = sysconfig.get_config_var("EXT_SUFFIX")
    include_dirs = []
    for include_dir in (
        sysconfig.get_paths()["include"],
        sysconfig.get_paths().get("platinclude"),
    ):
        if include_dir and include_dir not in include_dirs:
            include_dirs.append(include_dir)
    if not extension_suffix:
        raise AssertionError("Failed to determine Python extension suffix")

    module_path = tmp_path / f"chronon_rust_hybrid_fixture{extension_suffix}"
    cc = shutil.which("cc")
    if cc is None:
        pytest.skip("cc is required for hybrid Python/Rust integration tests")
    assert cc is not None

    compile_module_cmd = [
        cc,
        str(module_source_path),
        str(lib_path),
        f"-Wl,-rpath,{tmp_path}",
        "-o",
        str(module_path),
    ]
    for include_dir in reversed(include_dirs):
        compile_module_cmd.insert(1, f"-I{include_dir}")
    if sys.platform == "darwin":
        compile_module_cmd[1:1] = ["-bundle"]
        compile_module_cmd.extend(["-undefined", "dynamic_lookup"])
    else:
        compile_module_cmd[1:1] = ["-shared", "-fPIC"]

    compile_module_result = subprocess.run(
        compile_module_cmd,
        capture_output=True,
        text=True,
        check=False,
    )
    if compile_module_result.returncode != 0:
        raise AssertionError(
            "Rust hybrid Python module compilation failed:\n"
            f"stdout: {compile_module_result.stdout}\n"
            f"stderr: {compile_module_result.stderr}"
        )

    script_path = tmp_path / "rust_hybrid_fixture.py"
    script = driver_template_path.read_text()
    script = script.replace("__MODULE_DIR_LITERAL__", repr(str(tmp_path)))
    script = script.replace("__PORT__", str(port))
    script = script.replace("__SCENARIO_LITERAL__", scenario)
    script_path.write_text(script)

    source_text = source_path.read_text()

    return RustHybridFixturePaths(
        script=script_path,
        lib_path=lib_path,
        source_path=source_path,
        py_callback_line=_marker_line(script, "line_marker:py_callback"),
        module_line=(
            _marker_line(script, "line_marker:single_thread_module")
            if scenario == "single_thread"
            else _marker_line(script, "line_marker:mixed_threads_module")
        ),
        rust_entry_line=_marker_line(source_text, "line_marker:rust_entry"),
        rust_middle_line=_marker_line(source_text, "line_marker:rust_middle"),
        rust_leaf_line_range=(
            _marker_line(source_text, "line_marker:rust_leaf_loop_start"),
            _marker_line(source_text, "line_marker:rust_leaf_loop_end"),
        ),
        rust_native_leaf_line_range=(
            _marker_line(source_text, "line_marker:rust_native_leaf_loop_start"),
            _marker_line(source_text, "line_marker:rust_native_leaf_loop_end"),
        ),
    )

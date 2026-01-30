"""Pytest configuration and fixtures for chronon tests."""

import contextlib
import os
import socket
import subprocess
import sys
import textwrap
import time
from pathlib import Path
from typing import Generator, Iterator, NamedTuple

import pytest


SHORT_TIMEOUT = 10.0
FIFO_TIMEOUT = SHORT_TIMEOUT


class SubprocessInfo(NamedTuple):
    """Information about a test subprocess."""
    process: subprocess.Popen
    sock: socket.socket | None = None
    fifo: Path | None = None


def find_thread_with_function(sample: list, func_name: str) -> dict | None:
    """Find a thread containing a frame with the given function name."""
    for thread in sample:
        for frame in thread["frames"]:
            if frame["function"] == func_name:
                return thread
    return None


def find_thread_with_frame(sample: list, predicate) -> dict | None:
    """Find a thread containing a frame matching predicate."""
    for thread in sample:
        for frame in thread["frames"]:
            if predicate(frame):
                return thread
    return None


def find_frame(thread: dict, predicate) -> dict | None:
    """Find a frame matching predicate in a thread."""
    for frame in thread["frames"]:
        if predicate(frame):
            return frame
    return None


def get_function_names(thread: dict) -> list[str]:
    """Extract function names from a thread's frames."""
    return [frame["function"] for frame in thread["frames"]]


def get_thread_by_id(sample: list, thread_id: int) -> dict | None:
    """Find a thread by its native thread ID."""
    for thread in sample:
        if thread["id"] == thread_id:
            return thread
    return None


def get_thread_statuses(sample: list) -> dict:
    """Extract thread_id -> thread mapping from sample."""
    return {t["id"]: t for t in sample}


def assert_frame_matches(
    frame: dict,
    *,
    funcname: str | None = None,
    lineno: int | None = None,
    lineno_range: tuple[int, int] | None = None,
    filename_endswith: str | None = None,
    is_native: bool | None = None,
):
    """Assert that a frame matches expected values."""
    if funcname is not None:
        assert frame["function"] == funcname
    if lineno is not None:
        assert frame["line"] == lineno
    if lineno_range is not None:
        min_line, max_line = lineno_range
        assert min_line <= frame["line"] <= max_line
    if filename_endswith is not None:
        assert frame["file"].endswith(filename_endswith)
    if is_native is not None:
        assert frame["is_native"] == is_native


def assert_function_order(thread: dict, expected_functions: list[str]):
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


def _cleanup_process(proc: subprocess.Popen, timeout: float = SHORT_TIMEOUT):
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


def _cleanup_sockets(*sockets):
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


def _wait_for_signal(sock: socket.socket, expected: bytes, timeout: float = SHORT_TIMEOUT) -> bytes:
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
        except socket.timeout:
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
        except socket.timeout:
            raise RuntimeError(
                f"Timeout waiting for signals. "
                f"Expected: {expected_signals!r}, Got: {buffer[-200:]!r}"
            ) from None
    return buffer


def _parse_thread_id(buffer: bytes, prefix: bytes) -> int:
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
            tid_str = line[len(prefix):].strip()
            try:
                return int(tid_str)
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
) -> Generator[subprocess.Popen, None, None]:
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
    process = None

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
        response_holder = [None]
        error_holder = [None]

        def read_fifo():
            try:
                with open(fifo, "r") as fifo_file:
                    response_holder[0] = fifo_file.read()
            except Exception as e:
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
    port = _find_unused_port()

    socket_code = f"""
import socket
_test_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
_test_sock.connect(('localhost', {port}))
_test_sock.sendall(b"ready")
"""
    full_script = socket_code + script

    server_socket = None
    proc = None
    client_socket = None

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
def managed_subprocess(args: list, **kwargs) -> Iterator[subprocess.Popen]:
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
    proc = subprocess.Popen(args, **kwargs)
    try:
        yield proc
    finally:
        _cleanup_process(proc)


def busy_retry(timeout: float = SHORT_TIMEOUT):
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
def server_socket():
    """Create a server socket bound to an ephemeral port.

    Yields:
        Tuple of (socket, port) where socket is a listening server socket
        and port is the bound port number.

    Note:
        Socket is guaranteed to be cleaned up after the test, even on errors.
        Port may be reused by the OS immediately after socket is closed.
    """
    port = _find_unused_port()
    sock = None
    try:
        sock = _create_server_socket(port)
        yield sock, port
    finally:
        _cleanup_sockets(sock)


@pytest.fixture
def temp_script(tmp_path):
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
def fifo_script(tmp_path):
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


def retry_sample(profiler, predicate, timeout: float = SHORT_TIMEOUT):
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
    last_sample = None
    last_error = None
    for _ in busy_retry(timeout):
        try:
            sample = profiler.sample()
            last_sample = sample
            if predicate(sample):
                return sample
        except Exception as e:
            last_error = e

    msg = f"Predicate not satisfied after {timeout}s"
    if last_error:
        msg += f". Last error: {last_error}"
    if last_sample:
        msg += f". Last sample had {len(last_sample)} threads"
    raise RuntimeError(msg)

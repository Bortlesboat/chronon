"""Integration tests for chronon profiler.

Uses socket-based synchronization for deterministic sampling.
"""

import os
import sys
import sysconfig
from pathlib import Path

import pytest

from chronon.types import Profiler, SamplingMode

from .helpers import (
    ScriptFactory,
    ServerSocketFixture,
    _wait_for_signal,
    _wait_for_signals,
    assert_frame_matches,
    find_frame,
    find_thread_with_frame,
    find_thread_with_function,
    get_function_names,
    managed_subprocess,
    retry_sample,
)


class TestRemoteStackTrace:
    """Tests for basic remote stack trace functionality."""

    def test_remote_stack_trace(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
        """Test getting a stack trace with known call chain."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket, threading

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            def bar():                    # line 7
                for x in range(100):      # line 8
                    if x == 50:           # line 9
                        baz()             # line 10

            def baz():                    # line 12
                foo()                     # line 13

            def foo():                    # line 15
                sock.sendall(b"ready:thread\\n")  # line 16
                time.sleep(10_000)        # line 17

            t = threading.Thread(target=bar)  # line 19
            t.start()
            sock.sendall(b"ready:main\\n")
            t.join()
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signals(client, [b"ready:main", b"ready:thread"])

                profiler = Profiler(proc.pid)
                sample = retry_sample(
                    profiler,
                    lambda s: (
                        find_thread_with_frame(
                            s, lambda f: f.function == "foo" and f.line in (16, 17)
                        )
                        is not None
                    ),
                )

                thread = find_thread_with_frame(
                    sample, lambda f: f.function == "foo" and f.line in (16, 17)
                )

                # THEN

                assert thread is not None, "Expected thread with 'foo' not found"

                func_names = get_function_names(thread)
                assert func_names[:3] == ["foo", "baz", "bar"], (
                    f"Unexpected call chain: {func_names[:6]}"
                )

                foo_frame = find_frame(thread, lambda f: f.function == "foo")
                baz_frame = find_frame(thread, lambda f: f.function == "baz")
                bar_frame = find_frame(thread, lambda f: f.function == "bar")

                assert foo_frame is not None
                assert baz_frame is not None
                assert bar_frame is not None

                assert_frame_matches(foo_frame, funcname="foo", lineno_range=(16, 17))
                assert_frame_matches(baz_frame, funcname="baz", lineno=13)
                assert_frame_matches(bar_frame, funcname="bar", lineno=10)

                assert (
                    foo_frame.file
                    == baz_frame.file
                    == bar_frame.file
                    == str(script.resolve())
                )

            finally:
                client.close()

    def test_main_thread_module_frame(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
        """Test that main thread has <module> frame at correct line."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b"ready\\n")     # line 6
            time.sleep(10_000)            # line 7
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                sample = retry_sample(
                    profiler,
                    lambda s: (
                        find_thread_with_frame(
                            s, lambda f: f.function == "<module>" and f.line == 7
                        )
                        is not None
                    ),
                )

                thread = find_thread_with_frame(
                    sample, lambda f: f.function == "<module>"
                )

                # THEN

                assert thread is not None, "Main thread with <module> not found"

                module_frame = find_frame(thread, lambda f: f.function == "<module>")
                assert module_frame is not None
                assert_frame_matches(module_frame, funcname="<module>", lineno=7)

            finally:
                client.close()

    def test_frame_info_complete(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
        """Test that frame info includes all required fields."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import socket, time

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            def target_function():         # line 7
                sock.sendall(b"ready")      # line 8
                time.sleep(10_000)          # line 9

            target_function()               # line 11
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                sample = retry_sample(
                    profiler,
                    lambda s: (
                        find_thread_with_function(s, "target_function") is not None
                    ),
                )

                thread = find_thread_with_function(sample, "target_function")
                assert thread is not None
                target_frame = find_frame(
                    thread, lambda f: f.function == "target_function"
                )

                # THEN

                assert target_frame is not None

                assert (
                    target_frame.function,
                    target_frame.file,
                    type(target_frame.line),
                    type(target_frame.is_native),
                ) == ("target_function", str(script.resolve()), int, bool)

                assert_frame_matches(
                    target_frame,
                    funcname="target_function",
                    lineno_range=(8, 9),
                    is_native=False,
                )

                assert os.path.isabs(target_frame.file)
                assert Path(target_frame.file).resolve() == script.resolve()

            finally:
                client.close()


class TestThreadStatus:
    """Tests for thread status detection (GIL, on_cpu)."""

    def test_gil_status_detection(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
        """Test that has_gil status correctly identifies GIL holder."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket, threading

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            start_barrier = threading.Barrier(3)

            def sleeper():
                start_barrier.wait()
                time.sleep(10_000)

            def busy():
                start_barrier.wait()
                x = 0
                while True:
                    x = x + 1

            t1 = threading.Thread(target=sleeper)
            t2 = threading.Thread(target=busy)
            t1.start()
            t2.start()
            start_barrier.wait()

            sock.sendall(b'ready\\n')
            t1.join()
            t2.join()
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid, mode=SamplingMode.All)
                sample = retry_sample(profiler, lambda s: len(s) >= 2)

                # THEN

                assert len(sample) >= 2, (
                    f"Expected at least 2 threads, got {len(sample)}"
                )

                for thread in sample:
                    assert type(thread.has_gil) is bool

                # Free-threaded builds report active threads, which can overlap.
                if not sysconfig.get_config_var("Py_GIL_DISABLED"):
                    gil_holders = [t for t in sample if t.has_gil]
                    assert len(gil_holders) <= 1, (
                        f"Multiple GIL holders detected: {[t.id for t in gil_holders]}"
                    )

            finally:
                client.close()


class TestSamplingModes:
    """Tests for different sampling modes."""

    @pytest.mark.parametrize(
        "mode,expected_name",
        [
            (SamplingMode.All, "All"),
            (SamplingMode.CpuOnly, "CpuOnly"),
            (SamplingMode.GilOnly, "GilOnly"),
        ],
    )
    def test_sampling_mode_profiler(
        self,
        mode: SamplingMode,
        expected_name: str,
        server_socket: ServerSocketFixture,
        temp_script: ScriptFactory,
    ) -> None:
        """Test that different sampling modes work."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b"ready\\n")

            x = 0
            while True:
                x += 1
        """)

        # WHEN

        command = [sys.executable]
        if mode == SamplingMode.GilOnly and sysconfig.get_config_var("Py_GIL_DISABLED"):
            command.extend(["-X", "gil=1"])
        command.append(str(script))

        with managed_subprocess(command) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid, mode=mode)
                sample = retry_sample(profiler, lambda s: len(s) >= 1)

                # THEN

                assert type(sample) is list
                assert len(sample) >= 1, (
                    f"Expected at least one thread for mode {expected_name}"
                )

            finally:
                client.close()


def test_subinterpreter_snapshot_identity(server_socket, temp_script):
    pytest.importorskip("_interpreters")
    sock, port = server_socket
    code = f"""
import socket, time
def sub_worker():
    sock = socket.create_connection(('localhost', {port}))
    sock.sendall(b'ready\\n')
    time.sleep(1000)
sub_worker()
"""
    script = temp_script(f"""
        import _interpreters, threading
        sub = _interpreters.create()
        def main_worker():
            _interpreters.exec(sub, {code!r})
        thread = threading.Thread(target=main_worker)
        thread.start()
        thread.join()
    """)
    with managed_subprocess([sys.executable, str(script)]) as proc:
        client, _ = sock.accept()
        try:
            _wait_for_signal(client, b"ready")
            default = Profiler(proc.pid).sample()
            assert all(thread.interpreter_id == 0 for thread in default)
            assert find_thread_with_function(default, "sub_worker") is None
            profiler = Profiler(proc.pid, subinterpreters=True)
            sample = retry_sample(
                profiler,
                lambda sample: (
                    find_thread_with_function(sample, "sub_worker") is not None
                ),
            )
            thread = find_thread_with_function(sample, "sub_worker")
            assert thread is not None
            assert thread.interpreter_id == 1
            assert "main_worker" in get_function_names(thread)
            assert len({thread.id for thread in sample}) == len(sample) == 2
        finally:
            client.close()

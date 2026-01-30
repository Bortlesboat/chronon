"""Integration tests for chronon profiler.

Uses socket-based synchronization for deterministic sampling.
"""

import os
import sys
import time

import pytest

from chronon import Profiler, SamplingMode, is_python_process, profile_pid, read_profile

from .helpers import (
    SHORT_TIMEOUT,
    managed_subprocess,
    spawn_test_subprocess,
    _wait_for_signal,
    _wait_for_signals,
    retry_sample,
    find_thread_with_function,
    find_thread_with_frame,
    find_frame,
    get_function_names,
    assert_frame_matches,
)


class TestRemoteStackTrace:
    """Tests for basic remote stack trace functionality."""

    def test_remote_stack_trace(self, server_socket, temp_script):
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
                    lambda s: find_thread_with_frame(
                        s, lambda f: f["function"] == "foo" and f["line"] in (16, 17)
                    ) is not None,
                )

                thread = find_thread_with_frame(
                    sample, lambda f: f["function"] == "foo" and f["line"] in (16, 17)
                )

                # THEN

                assert thread, "Expected thread with 'foo' not found"

                func_names = get_function_names(thread)
                assert func_names[:3] == ["foo", "baz", "bar"], (
                    f"Unexpected call chain: {func_names[:6]}"
                )

                foo_frame = find_frame(thread, lambda f: f["function"] == "foo")
                baz_frame = find_frame(thread, lambda f: f["function"] == "baz")
                bar_frame = find_frame(thread, lambda f: f["function"] == "bar")

                assert foo_frame
                assert baz_frame
                assert bar_frame

                assert_frame_matches(foo_frame, funcname="foo", lineno_range=(16, 17))
                assert_frame_matches(baz_frame, funcname="baz", lineno=13)
                assert_frame_matches(bar_frame, funcname="bar", lineno=10)

                assert foo_frame["file"] == baz_frame["file"] == bar_frame["file"]
                assert foo_frame["file"].endswith(".py")

            finally:
                client.close()

    def test_main_thread_module_frame(self, server_socket, temp_script):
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
                    lambda s: find_thread_with_frame(
                        s, lambda f: f["function"] == "<module>" and f["line"] == 7
                    ) is not None,
                )

                thread = find_thread_with_frame(
                    sample, lambda f: f["function"] == "<module>"
                )

                # THEN

                assert thread, "Main thread with <module> not found"

                module_frame = find_frame(thread, lambda f: f["function"] == "<module>")
                assert_frame_matches(module_frame, funcname="<module>", lineno=7)

            finally:
                client.close()

    def test_frame_info_complete(self, server_socket, temp_script):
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
                    lambda s: find_thread_with_function(s, "target_function") is not None,
                )

                thread = find_thread_with_function(sample, "target_function")
                target_frame = find_frame(
                    thread, lambda f: f["function"] == "target_function"
                )

                # THEN

                assert target_frame

                assert "file" in target_frame
                assert "function" in target_frame
                assert "line" in target_frame
                assert "is_native" in target_frame

                assert_frame_matches(
                    target_frame,
                    funcname="target_function",
                    lineno_range=(8, 9),
                    filename_endswith=".py",
                    is_native=False,
                )

                assert os.path.isabs(target_frame["file"])
                assert os.path.exists(target_frame["file"])

            finally:
                client.close()


class TestThreadStatus:
    """Tests for thread status detection (GIL, on_cpu)."""

    def test_gil_status_detection(self, server_socket, temp_script):
        """Test that has_gil status correctly identifies GIL holder."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket, threading

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            ready_count = 0
            lock = threading.Lock()

            def sleeper():
                global ready_count
                with lock:
                    ready_count += 1
                time.sleep(10_000)

            def busy():
                global ready_count
                with lock:
                    ready_count += 1
                x = 0
                while True:
                    x = x + 1

            t1 = threading.Thread(target=sleeper)
            t2 = threading.Thread(target=busy)
            t1.start()
            t2.start()

            while True:
                with lock:
                    if ready_count >= 2:
                        break
                time.sleep(0.01)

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

                assert len(sample) >= 2, f"Expected at least 2 threads, got {len(sample)}"

                for thread in sample:
                    assert "has_gil" in thread
                    assert isinstance(thread["has_gil"], bool)

                gil_holders = [t for t in sample if t["has_gil"]]
                assert len(gil_holders) <= 1, (
                    f"Multiple GIL holders detected: {[t['id'] for t in gil_holders]}"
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
    def test_sampling_mode_profiler(self, mode, expected_name, server_socket, temp_script):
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

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid, mode=mode)
                sample = retry_sample(profiler, lambda s: isinstance(s, list))

                # THEN

                assert isinstance(sample, list), (
                    f"Expected list for mode {expected_name}, got {type(sample).__name__}"
                )

            finally:
                client.close()


class TestMultipleThreads:
    """Tests for multi-threaded scenarios."""

    def test_multiple_threads_stack_traces(self, server_socket, temp_script):
        """Test that we get correct stack traces for multiple threads."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket, threading

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            threads_active = 0

            def thread_func_1():              # line 9
                thread_func_2()               # line 10

            def thread_func_2():              # line 12
                thread_func_3()               # line 13

            def thread_func_3():              # line 15
                global threads_active
                threads_active += 1
                time.sleep(10_000)            # line 18

            def main_func():                  # line 20
                threads = [threading.Thread(target=thread_func_1) for _ in range(3)]
                for t in threads:
                    t.start()
                while threads_active != 3:
                    time.sleep(0.01)
                sock.sendall(b'ready\\n')
                for t in threads:
                    t.join()

            main_func()                       # line 30
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                sample = retry_sample(profiler, lambda s: len(s) >= 4)

                # THEN

                assert len(sample) >= 4, f"Expected >= 4 threads, got {len(sample)}"

                worker_threads = [
                    t for t in sample
                    if find_frame(t, lambda f: f["function"] == "thread_func_3") is not None
                ]

                assert len(worker_threads) == 3, (
                    f"Expected 3 worker threads, found {len(worker_threads)}"
                )

                for thread in worker_threads:
                    func_names = get_function_names(thread)
                    our_funcs = [f for f in func_names if f.startswith("thread_func")]
                    assert our_funcs == ["thread_func_3", "thread_func_2", "thread_func_1"]

                    func3_frame = find_frame(thread, lambda f: f["function"] == "thread_func_3")
                    func2_frame = find_frame(thread, lambda f: f["function"] == "thread_func_2")
                    func1_frame = find_frame(thread, lambda f: f["function"] == "thread_func_1")

                    assert_frame_matches(func3_frame, funcname="thread_func_3", lineno=18)
                    assert_frame_matches(func2_frame, funcname="thread_func_2", lineno=13)
                    assert_frame_matches(func1_frame, funcname="thread_func_1", lineno=10)

            finally:
                client.close()

    def test_thread_ids_unique(self, server_socket, temp_script):
        """Test that thread IDs are unique."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket, threading

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            ready = 0

            def worker():
                global ready
                ready += 1
                time.sleep(10_000)

            threads = [threading.Thread(target=worker) for _ in range(3)]
            for t in threads:
                t.start()

            while ready < 3:
                time.sleep(0.01)
            sock.sendall(b'ready\\n')
            for t in threads:
                t.join()
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                sample = retry_sample(profiler, lambda s: len(s) >= 4)

                thread_ids = [t["id"] for t in sample]

                # THEN

                assert len(thread_ids) == len(set(thread_ids)), (
                    f"Duplicate thread IDs found: {thread_ids}"
                )

            finally:
                client.close()


class TestProfileRecording:
    """Tests for profile recording and reading."""

    def test_profile_captures_call_stack(self, server_socket, temp_script, tmp_path):
        """Test that profile_pid captures the expected call stack."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            def inner():                      # line 7
                sock.sendall(b"ready\\n")     # line 8
                time.sleep(10_000)            # line 9

            def outer():                      # line 11
                inner()                       # line 12

            outer()                           # line 14
        """)

        output_path = tmp_path / "profile.bin"

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                sample_count = profile_pid(
                    proc.pid,
                    str(output_path),
                    duration_secs=0.5,
                    sample_interval_us=10000,
                )

                profile = read_profile(str(output_path))
                func_times = profile.function_times()
                func_names = {key[1] for key in func_times.keys()}

                # THEN

                assert sample_count > 0
                assert output_path.exists()
                assert profile.sample_count > 0
                assert "inner" in func_names
                assert "outer" in func_names

            finally:
                client.close()

    def test_collapsed_stacks_format(self, server_socket, temp_script, tmp_path):
        """Test that collapsed_stacks produces correct format for flamegraphs."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            def leaf():                       # line 7
                sock.sendall(b"ready\\n")     # line 8
                time.sleep(10_000)            # line 9

            def middle():                     # line 11
                leaf()                        # line 12

            def outer():                      # line 14
                middle()                      # line 15

            outer()                           # line 17
        """)

        output_path = tmp_path / "profile.bin"

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profile_pid(
                    proc.pid,
                    str(output_path),
                    duration_secs=0.3,
                    sample_interval_us=10000,
                )

                profile = read_profile(str(output_path))
                stacks = profile.collapsed_stacks()

                # THEN

                assert output_path.exists()
                assert len(stacks) > 0

                for stack_str, count in stacks.items():
                    assert isinstance(stack_str, str)
                    assert isinstance(count, int)
                    assert count > 0

                    frames = stack_str.split(";")
                    for frame in frames:
                        assert "(" in frame and ")" in frame

            finally:
                client.close()


class TestExtendedThreadStatus:
    """Tests for extended thread status flags."""

    def test_thread_status_fields(self, server_socket, temp_script):
        """Test that thread status includes all expected fields."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b"ready\\n")
            time.sleep(10_000)
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                sample = retry_sample(profiler, lambda s: len(s) >= 1)

                thread = sample[0]

                # THEN

                assert len(sample) >= 1
                expected_fields = [
                    "id", "has_gil", "on_cpu", "cpu_unknown",
                    "gil_requested", "has_exception", "in_gc", "frames",
                ]
                missing_fields = [f for f in expected_fields if f not in thread]
                assert not missing_fields, f"Missing fields: {missing_fields}"

            finally:
                client.close()

    def test_python_version(self, server_socket, temp_script):
        """Test that python_version returns correct version."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b"ready\\n")
            time.sleep(10_000)
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                major, minor, micro = profiler.python_version()

                # THEN

                assert major == sys.version_info.major
                assert minor == sys.version_info.minor
                assert isinstance(micro, int) and micro >= 0

            finally:
                client.close()

    def test_blocking_mode(self, server_socket, temp_script):
        """Test that blocking mode can be enabled."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b"ready\\n")
            time.sleep(10_000)
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid, blocking=True)
                sample = retry_sample(profiler, lambda s: len(s) >= 1)

                # THEN

                assert len(sample) >= 1
                assert len(sample[0]["frames"]) > 0

            finally:
                client.close()


class TestNativeStack:
    """Tests for native stack unwinding."""

    def test_native_mode_frames(self, server_socket, temp_script):
        """Test that native mode includes native frames."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b"ready\\n")
            time.sleep(10_000)
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid, native=True)
                sample = retry_sample(profiler, lambda s: len(s) >= 1)

                # THEN

                assert len(sample) >= 1

                for thread in sample:
                    assert len(thread["frames"]) > 0

                    for frame in thread["frames"]:
                        assert "is_native" in frame
                        assert isinstance(frame["is_native"], bool)

                        if frame["is_native"]:
                            assert "function" in frame
                            assert "file" in frame
                            assert len(frame["function"]) > 0
                        else:
                            assert "line" in frame
                            assert isinstance(frame["line"], int)
                            assert frame["line"] > 0

            finally:
                client.close()


class TestEdgeCases:
    """Tests for edge cases and error handling."""

    def test_attach_to_self(self):
        """Test attaching profiler to current process."""
        # WHEN

        profiler = Profiler(os.getpid())
        sample = profiler.sample()

        # THEN

        assert len(sample) >= 1
        assert len(sample[0]["frames"]) > 0

    def test_profiler_nonexistent_pid(self):
        """Test that profiler raises for nonexistent PID."""
        # GIVEN/WHEN/THEN

        with pytest.raises(Exception):
            Profiler(999999999)

    def test_profiler_non_python_process(self):
        """Test that profiler raises for non-Python process."""
        # GIVEN

        with managed_subprocess(["sleep", "10"]) as proc:
            # WHEN/THEN

            with pytest.raises(Exception):
                Profiler(proc.pid)

    def test_is_python_process_on_sleep(self):
        """Test is_python_process returns False for non-Python process."""
        # GIVEN

        with managed_subprocess(["sleep", "10"]) as proc:
            # WHEN

            result = is_python_process(proc.pid)

            # THEN

            assert not result

    def test_is_python_process_on_python(self, server_socket, temp_script):
        """Test is_python_process returns True for Python process."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import socket, time

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b'ready\\n')
            time.sleep(10_000)
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")
                result = is_python_process(proc.pid)

                # THEN

                assert result

            finally:
                client.close()

    def test_profiler_after_process_exit(self, server_socket, temp_script):
        """Test behavior when process exits."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b'ready\\n')
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")
                proc.wait(timeout=5)

                # THEN

                with pytest.raises(Exception):
                    Profiler(proc.pid)

            finally:
                client.close()

    def test_multiple_samples_same_profiler(self, server_socket, temp_script):
        """Test that we can take multiple samples with the same profiler instance."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import socket, time

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))
            sock.sendall(b'ready\\n')
            time.sleep(10_000)
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)

                # THEN

                for i in range(3):
                    sample = profiler.sample()
                    assert len(sample) >= 1

            finally:
                client.close()


class TestDeepRecursion:
    """Tests for deep recursion scenarios."""

    def test_deep_recursion(self, server_socket, temp_script):
        """Test that deep recursive stacks are captured correctly."""
        # GIVEN

        MAX_DEPTH = 50
        sock, port = server_socket
        script = temp_script(f"""
            import time, socket

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            def recursive(depth, max_depth):     # line 7
                if depth >= max_depth:           # line 8
                    sock.sendall(b"ready")
                    time.sleep(10_000)           # line 10
                else:
                    recursive(depth + 1, max_depth)  # line 12

            recursive(0, {MAX_DEPTH})            # line 14
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                sample = retry_sample(
                    profiler,
                    lambda s: find_thread_with_function(s, "recursive") is not None,
                )

                thread = find_thread_with_function(sample, "recursive")

                # THEN

                assert thread

                recursive_frames = [
                    f for f in thread["frames"] if f["function"] == "recursive"
                ]

                assert len(recursive_frames) == MAX_DEPTH + 1

                deepest = recursive_frames[0]
                assert_frame_matches(deepest, funcname="recursive", lineno=10)

                for frame in recursive_frames[1:]:
                    assert_frame_matches(frame, funcname="recursive", lineno=12)

            finally:
                client.close()

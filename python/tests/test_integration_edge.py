"""Integration tests for chronon profiler.

Uses socket-based synchronization for deterministic sampling.
"""

import os
import sys
import time
from pathlib import Path

import pytest

from chronon import Profiler, SamplingMode, is_python_process, read_profile

from .helpers import (
    SHORT_TIMEOUT,
    ScriptFactory,
    ServerSocketFixture,
    managed_subprocess,
    spawn_test_subprocess,
    _wait_for_signal,
    _wait_for_signals,
    retry_sample,
    find_thread_with_function,
    find_thread_with_frame,
    find_frame,
    get_function_names,
    count_threads_at,
    assert_frame_matches,
    profile_process_blocking,
)

class TestEdgeCases:
    """Tests for edge cases and error handling."""

    def test_is_python_process_on_python(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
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

                assert result is True

            finally:
                client.close()

    def test_profiler_after_process_exit(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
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

                with pytest.raises(RuntimeError, match="failed to attach to target process"):
                    Profiler(proc.pid)

            finally:
                client.close()

    def test_multiple_samples_same_profiler(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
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
                    assert len(sample) >= 1, "Expected at least one sampled thread"

            finally:
                client.close()


class TestDeepRecursion:
    """Tests for deep recursion scenarios."""

    def test_deep_recursion(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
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
                # Retry until the deepest frame reaches time.sleep (line 10).
                sample = retry_sample(
                    profiler,
                    lambda s: count_threads_at(s, "recursive", 10) >= 1,
                )

                thread = find_thread_with_function(sample, "recursive")

                # THEN

                assert thread is not None

                recursive_frames = [
                    f for f in thread.frames if f.function == "recursive"
                ]

                assert len(recursive_frames) == MAX_DEPTH + 1

                deepest = recursive_frames[0]
                assert_frame_matches(deepest, funcname="recursive", lineno=10)

                for frame in recursive_frames[1:]:
                    assert_frame_matches(frame, funcname="recursive", lineno=12)

            finally:
                client.close()

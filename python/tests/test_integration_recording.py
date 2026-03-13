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
    assert_frame_matches,
    profile_process_blocking,
    require_child_attach_permissions,
    require_native_attach_permissions,
)

class TestProfileRecording:
    """Tests for profile recording and reading."""

    def test_profile_captures_call_stack(
        self,
        server_socket: ServerSocketFixture,
        temp_script: ScriptFactory,
        tmp_path: Path,
    ) -> None:
        """Test that profile_process captures the expected call stack."""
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

                sample_count = profile_process_blocking(
                    proc.pid,
                    str(output_path),
                    duration_secs=0.5,
                    sample_interval_us=10000,
                )

                profile = read_profile(str(output_path))
                payload = profile._heatmap_data(str(script))
                collapsed = payload.collapsed_stacks
                stacks = [row.stack for row in collapsed]

                # THEN

                assert sample_count > 0
                assert output_path.exists()
                assert profile.sample_count == sample_count
                assert sum(row.count for row in collapsed) == sample_count
                parsed_stacks = [
                    [frame.split(" (", 1)[0] for frame in stack.split(";")]
                    for stack in stacks
                ]
                function_names = {
                    func_name for stack in parsed_stacks for func_name in stack
                }
                assert {"inner", "outer"} <= function_names
                assert any(
                    "inner" in stack_functions and "outer" in stack_functions
                    for stack_functions in parsed_stacks
                )

            finally:
                client.close()

    def test_collapsed_stacks_format(
        self,
        server_socket: ServerSocketFixture,
        temp_script: ScriptFactory,
        tmp_path: Path,
    ) -> None:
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

                profile_process_blocking(
                    proc.pid,
                    str(output_path),
                    duration_secs=0.3,
                    sample_interval_us=10000,
                )

                profile = read_profile(str(output_path))
                stacks = profile._heatmap_data(str(script)).collapsed_stacks

                # THEN

                assert output_path.exists()
                assert len(stacks) > 0
                assert sum(row.count for row in stacks) == profile.sample_count

                for row in stacks:
                    stack_str = row.stack
                    count = row.count
                    assert type(stack_str) is str
                    assert type(count) is int
                    assert count > 0

                    frames = stack_str.split(";")
                    for frame in frames:
                        assert frame.count("(") == 1
                        assert frame.count(")") == 1
                        assert frame.index("(") < frame.index(")")

            finally:
                client.close()


class TestExtendedThreadStatus:
    """Tests for extended thread status flags."""

    def test_thread_status_fields(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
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

                assert len(sample) >= 1, "Expected at least one sampled thread"
                expected_fields = [
                    "id",
                    "has_gil",
                    "on_cpu",
                    "cpu_unknown",
                    "gil_requested",
                    "has_exception",
                    "in_gc",
                    "frames",
                ]
                missing_fields = [f for f in expected_fields if not hasattr(thread, f)]
                assert not missing_fields, f"Missing fields: {missing_fields}"

            finally:
                client.close()

    def test_python_version(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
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
                assert micro == sys.version_info.micro

            finally:
                client.close()

    def test_blocking_mode(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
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

                assert len(sample) >= 1, "Expected at least one sampled thread"
                assert any(len(thread.frames) > 0 for thread in sample)
                assert len({thread.id for thread in sample}) == len(sample)

            finally:
                client.close()


class TestNativeStack:
    """Tests for native stack unwinding."""

    def test_native_mode_frames(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
        """Test that native mode includes native frames."""
        require_native_attach_permissions()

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

                assert len(sample) >= 1, "Expected at least one sampled thread"

                for thread in sample:
                    assert len(thread.frames) > 0

                    for frame in thread.frames:
                        assert type(frame.is_native) is bool

                        if frame.is_native:
                            assert type(frame.function) is str
                            assert type(frame.file) is str
                            assert frame.function != ""
                        else:
                            assert type(frame.line) is int
                            assert frame.line > 0

            finally:
                client.close()

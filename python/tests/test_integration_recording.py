"""Integration tests for chronon profiler.

Uses socket-based synchronization for deterministic sampling.
"""

import sys
from pathlib import Path

import pytest

from chronon import read_profile
from chronon.types import FrameSnapshot, Profiler, ThreadSnapshot

from .helpers import (
    RustHybridFixturePaths,
    ScriptFactory,
    ServerSocketFixture,
    _wait_for_signal,
    _wait_for_signals,
    assert_frame_matches,
    build_rust_hybrid_fixture,
    managed_subprocess,
    profile_process_blocking,
    require_native_attach_permissions,
    retry_sample,
)

RUST_HYBRID_SOURCE_SUFFIX = "tests/fixtures/rust_hybrid_ctypes/lib.rs"
EXPECTED_SINGLE_THREAD_HYBRID_STACK = [
    ("rust_leaf", True),
    ("py_callback", False),
    ("rust_middle", True),
    ("rust_entry", True),
    ("<module>", False),
]
EXPECTED_MIXED_THREAD_HYBRID_STACK = [
    ("rust_leaf", True),
    ("py_callback", False),
    ("rust_middle", True),
    ("rust_entry", True),
]


def _find_expected_rust_hybrid_frames(
    sample: list[ThreadSnapshot],
    expected: list[tuple[str, bool]],
) -> tuple[ThreadSnapshot, list[FrameSnapshot]] | None:
    for thread in sample:
        matched = []
        next_index = 0
        for frame in thread.frames:
            function, is_native = expected[next_index]
            if frame.function == function and frame.is_native == is_native:
                matched.append(frame)
                next_index += 1
                if next_index == len(expected):
                    return thread, matched
    return None


def _hybrid_leaf_settled_in_loop(
    sample: list[ThreadSnapshot],
    expected: list[tuple[str, bool]],
    leaf_line_range: tuple[int, int],
) -> bool:
    """Return True once the hybrid stack is present and its leaf is in the loop.

    ``rust_leaf`` emits the readiness signal before entering its infinite loop,
    so a sample taken in the brief window after the signal is delivered but
    before the loop is reached would resolve the leaf to the ``send_ready_signal``
    call site rather than the loop body. Requiring the leaf line to fall inside
    the loop range makes ``retry_sample`` wait for that steady state.
    """
    matched = _find_expected_rust_hybrid_frames(sample, expected)
    if matched is None:
        return False
    _, frames = matched
    min_line, max_line = leaf_line_range
    return min_line <= frames[0].line <= max_line


def _find_mixed_threads_main_thread(
    sample: list[ThreadSnapshot],
    script_path: Path,
    module_line: int,
) -> ThreadSnapshot | None:
    for thread in sample:
        for frame in thread.frames:
            if (
                not frame.is_native
                and frame.function == "<module>"
                and frame.file == str(script_path)
                and frame.line == module_line
            ):
                return thread
    return None


def _assert_python_frame_metadata(
    frame: FrameSnapshot, function: str, script_path: Path, line: int
) -> None:
    assert_frame_matches(
        frame,
        funcname=function,
        lineno=line,
        filename_endswith=str(script_path),
        is_native=False,
    )


def _assert_native_frame_metadata(
    frame: FrameSnapshot,
    fixture: RustHybridFixturePaths,
    *,
    function: str,
    line_range: tuple[int, int] | None = None,
) -> None:
    assert_frame_matches(
        frame,
        funcname=function,
        lineno_range=line_range,
        filename_endswith=fixture.lib_path.name,
        is_native=True,
    )
    assert frame.file != ""
    assert "<unknown>" not in frame.file


def _retry_native_sample_or_skip(
    profiler: Profiler,
    predicate,
) -> list[ThreadSnapshot]:
    try:
        return retry_sample(profiler, predicate)
    except RuntimeError as exc:
        if "does not have permission to access the target process" in str(exc):
            pytest.skip(str(exc))
        raise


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
                payload = profile._heatmap_data(str(script))
                stacks = payload.collapsed_stacks

                # THEN

                assert output_path.exists()
                assert len(stacks) > 0
                assert sum(row.count for row in stacks) == profile.sample_count
                matching_stack = next(
                    row.stack
                    for row in stacks
                    if all(name in row.stack for name in ("outer", "middle", "leaf"))
                )
                names = [frame.split(" (", 1)[0] for frame in matching_stack.split(";")]
                assert (
                    names.index("outer") < names.index("middle") < names.index("leaf")
                )
                assert payload.self_line_times.get(9, 0) > 0
                assert 15 not in payload.self_line_times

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
                # A pending native thread stop can report a thread without frames.
                sample = retry_sample(
                    profiler, lambda s: bool(s) and all(t.frames for t in s)
                )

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

    def test_profile_process_preserves_native_frame_kind(
        self, server_socket: ServerSocketFixture, tmp_path: Path
    ) -> None:
        require_native_attach_permissions()
        sock, port = server_socket
        fixture = build_rust_hybrid_fixture(tmp_path, port, scenario="single_thread")
        output_path = tmp_path / "native_profile.bin"

        with managed_subprocess([sys.executable, str(fixture.script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")
                profile_process_blocking(
                    proc.pid,
                    str(output_path),
                    duration_secs=0.5,
                    sample_interval_us=10000,
                    native=True,
                )
                profile = read_profile(str(output_path))
                frames = [frame for sample in profile for frame in sample]

                assert any(
                    frame.function == "rust_leaf" and frame.is_native
                    for frame in frames
                )
                assert any(
                    frame.function == "py_callback" and not frame.is_native
                    for frame in frames
                )
            finally:
                client.close()

    def test_native_mode_python_rust_interleaving(
        self, server_socket: ServerSocketFixture, tmp_path: Path
    ) -> None:
        """Test that native mode resolves real Rust symbols in a hybrid Python stack."""
        require_native_attach_permissions()

        # GIVEN

        sock, port = server_socket
        fixture: RustHybridFixturePaths = build_rust_hybrid_fixture(
            tmp_path, port, scenario="single_thread"
        )

        # WHEN

        with managed_subprocess([sys.executable, str(fixture.script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid, native=True)
                sample = _retry_native_sample_or_skip(
                    profiler,
                    lambda s: _hybrid_leaf_settled_in_loop(
                        s,
                        EXPECTED_SINGLE_THREAD_HYBRID_STACK,
                        fixture.rust_leaf_line_range,
                    ),
                )

                matched = _find_expected_rust_hybrid_frames(
                    sample, EXPECTED_SINGLE_THREAD_HYBRID_STACK
                )
                assert matched is not None, (
                    "Expected Python/Rust hybrid frame order not found"
                )
                _thread, frames = matched
                module_line = fixture.module_line
                assert module_line is not None, (
                    "single-thread fixture missing module line"
                )

                # THEN

                assert [frame.function for frame in frames] == [
                    function
                    for function, _is_native in EXPECTED_SINGLE_THREAD_HYBRID_STACK
                ]
                assert [frame.is_native for frame in frames] == [
                    is_native
                    for _function, is_native in EXPECTED_SINGLE_THREAD_HYBRID_STACK
                ]

                _assert_native_frame_metadata(
                    frames[0],
                    fixture,
                    function="rust_leaf",
                    line_range=fixture.rust_leaf_line_range,
                )
                _assert_python_frame_metadata(
                    frames[1], "py_callback", fixture.script, fixture.py_callback_line
                )
                _assert_native_frame_metadata(
                    frames[2],
                    fixture,
                    function="rust_middle",
                    line_range=(fixture.rust_middle_line - 1, fixture.rust_middle_line),
                )
                _assert_native_frame_metadata(
                    frames[3],
                    fixture,
                    function="rust_entry",
                    line_range=(fixture.rust_entry_line - 1, fixture.rust_entry_line),
                )
                _assert_python_frame_metadata(
                    frames[4],
                    "<module>",
                    fixture.script,
                    module_line,
                )
                assert fixture.source_path.as_posix().endswith(
                    RUST_HYBRID_SOURCE_SUFFIX
                )

            finally:
                client.close()

    def test_native_mode_python_rust_mixed_threads(
        self, server_socket: ServerSocketFixture, tmp_path: Path
    ) -> None:
        """Test that native mode distinguishes hybrid and native-only Rust worker threads."""
        require_native_attach_permissions()

        # GIVEN

        sock, port = server_socket
        fixture: RustHybridFixturePaths = build_rust_hybrid_fixture(
            tmp_path, port, scenario="mixed_threads"
        )

        # WHEN

        with managed_subprocess([sys.executable, str(fixture.script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signals(client, [b"hybrid_ready", b"native_ready"])

                profiler = Profiler(proc.pid, native=True)
                module_line = fixture.module_line
                assert module_line is not None, (
                    "mixed-thread fixture missing module line"
                )
                sample = _retry_native_sample_or_skip(
                    profiler,
                    lambda s: (
                        _hybrid_leaf_settled_in_loop(
                            s,
                            EXPECTED_MIXED_THREAD_HYBRID_STACK,
                            fixture.rust_leaf_line_range,
                        )
                        and _find_mixed_threads_main_thread(
                            s, fixture.script, module_line
                        )
                        is not None
                    ),
                )

                matched = _find_expected_rust_hybrid_frames(
                    sample, EXPECTED_MIXED_THREAD_HYBRID_STACK
                )
                main_thread = _find_mixed_threads_main_thread(
                    sample, fixture.script, module_line
                )
                assert matched is not None, (
                    "Expected Python/Rust hybrid worker thread not found"
                )
                assert main_thread is not None, (
                    "Expected mixed-thread Python main thread not found"
                )
                _thread, hybrid_frames = matched

                # THEN

                assert [frame.function for frame in hybrid_frames] == [
                    function
                    for function, _is_native in EXPECTED_MIXED_THREAD_HYBRID_STACK
                ]
                assert [frame.is_native for frame in hybrid_frames] == [
                    is_native
                    for _function, is_native in EXPECTED_MIXED_THREAD_HYBRID_STACK
                ]

                _assert_native_frame_metadata(
                    hybrid_frames[0],
                    fixture,
                    function="rust_leaf",
                    line_range=fixture.rust_leaf_line_range,
                )
                _assert_python_frame_metadata(
                    hybrid_frames[1],
                    "py_callback",
                    fixture.script,
                    fixture.py_callback_line,
                )
                _assert_native_frame_metadata(
                    hybrid_frames[2],
                    fixture,
                    function="rust_middle",
                    line_range=(fixture.rust_middle_line - 1, fixture.rust_middle_line),
                )
                _assert_native_frame_metadata(
                    hybrid_frames[3],
                    fixture,
                    function="rust_entry",
                    line_range=(fixture.rust_entry_line - 1, fixture.rust_entry_line),
                )

                module_frame = next(
                    (
                        frame
                        for frame in main_thread.frames
                        if not frame.is_native
                        and frame.function == "<module>"
                        and frame.file == str(fixture.script)
                        and frame.line == module_line
                    ),
                    None,
                )
                assert module_frame is not None, (
                    "Expected <module> frame in main thread"
                )
                _assert_python_frame_metadata(
                    module_frame, "<module>", fixture.script, module_line
                )
                assert all(
                    frame.function
                    not in {"rust_leaf", "rust_middle", "rust_entry", "py_callback"}
                    for frame in main_thread.frames
                )

            finally:
                client.close()

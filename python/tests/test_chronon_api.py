"""Tests for the chronon profiler extension."""

import ast
import importlib.util
import os
import sys
from importlib import import_module, reload
from importlib.metadata import version as pkg_version
from pathlib import Path

import pytest

import chronon
from chronon import (
    is_python_process,
)
from chronon.types import Profiler, SamplingMode

from .helpers import (
    build_native_sleep_fixture,
    managed_subprocess,
)


class TestImports:
    """Test that all public API is importable."""

    def test_module_version(self) -> None:
        """Test that module has a version attribute."""
        # GIVEN
        # WHEN/THEN

        assert hasattr(chronon, "__version__")
        assert isinstance(chronon.__version__, str)
        assert chronon.__version__ == pkg_version("chronon-profiler")

    def test_public_api(self) -> None:
        """Test that all expected public API symbols are available."""
        # GIVEN

        expected_api = [
            "profile_process",
            "profile_self",
            "stream_process",
            "stream_self",
            "is_python_process",
            "read_profile",
            "open",
            "types",
        ]

        # WHEN/THEN

        for api_name in expected_api:
            assert hasattr(chronon, api_name)

        for moved_name in ["Profiler", "SamplingMode", "Profile", "Sample", "Frame"]:
            assert not hasattr(chronon, moved_name)

    def test_public_types_namespace(self) -> None:
        """Test that public types live under chronon.types."""
        assert import_module("chronon.types") is chronon.types
        assert sys.modules["chronon.types"] is chronon.types
        assert importlib.util.find_spec("chronon.types") is not None
        assert reload(chronon.types) is chronon.types
        assert chronon.types.__name__ == "chronon.types"
        assert chronon.types.Profiler is Profiler
        assert chronon.types.SamplingMode is SamplingMode
        assert chronon.types.Profiler.__module__ == "chronon.types"
        assert chronon.types.Profile.__module__ == "chronon.types"

        namespace: dict[str, object] = {
            "__package__": "sentinel.package",
            "__doc__": "sentinel doc",
        }
        exec("from chronon.types import *", namespace)  # noqa: S102
        assert namespace["__package__"] == "sentinel.package"
        assert namespace["__doc__"] == "sentinel doc"

    def test_runtime_types_match_stub_classes(self) -> None:
        """Keep the native runtime namespace and type stub in sync."""
        stub = ast.parse(
            (Path(__file__).parents[1] / "chronon" / "types.pyi").read_text()
        )
        stub_names = {
            node.name
            for node in stub.body
            if isinstance(node, (ast.ClassDef, ast.FunctionDef))
        }
        stub_names.update(
            target.id
            for node in stub.body
            if isinstance(node, ast.Assign)
            for target in node.targets
            if isinstance(target, ast.Name) and not target.id.startswith("_")
        )
        stub_names.update(
            node.target.id
            for node in stub.body
            if isinstance(node, ast.AnnAssign)
            and isinstance(node.target, ast.Name)
            and not node.target.id.startswith("_")
        )
        runtime_names = {
            name for name in vars(chronon.types) if not name.startswith("_")
        }

        assert runtime_names == stub_names


class TestSamplingMode:
    """Test SamplingMode enum."""

    @pytest.mark.parametrize(
        "mode,expected_value",
        [
            (SamplingMode.All, 0),
            (SamplingMode.CpuOnly, 1),
            (SamplingMode.GilOnly, 2),
            (SamplingMode.Exception, 3),
        ],
    )
    def test_sampling_mode_values(
        self, mode: SamplingMode, expected_value: int
    ) -> None:
        """Test that SamplingMode has expected numeric values."""
        # GIVEN
        # WHEN/THEN

        assert mode == expected_value

    def test_sampling_mode_comparison(self) -> None:
        """Test that SamplingMode values can be compared."""
        # GIVEN
        # WHEN/THEN

        assert SamplingMode.All == SamplingMode.All
        assert SamplingMode.All != SamplingMode.CpuOnly


class TestIsPythonProcess:
    """Test is_python_process function."""

    def test_current_process_is_python(self) -> None:
        """Test that current process is correctly identified as Python."""
        # WHEN

        result = is_python_process(os.getpid())

        # THEN

        assert result is True

    def test_nonexistent_pid(self) -> None:
        """Test that nonexistent PID returns False."""
        # WHEN

        result = is_python_process(999999999)

        # THEN

        assert result is False

    def test_non_python_process(self, tmp_path: Path) -> None:
        """Test that non-Python process returns False."""
        # GIVEN

        with managed_subprocess(
            [str(build_native_sleep_fixture(tmp_path)), "30"]
        ) as proc:
            # WHEN

            result = is_python_process(proc.pid)

            # THEN

            assert result is False


class TestProfiler:
    """Test Profiler class."""

    def test_profiler_attach_to_self(self) -> None:
        """Test that profiler can attach to current process."""
        # WHEN

        profiler = Profiler(os.getpid())

        # THEN

        assert isinstance(profiler, Profiler)
        assert (
            repr(profiler)
            == f"Profiler(pid={os.getpid()}, mode=All, native=False, blocking=False)"
        )

    @pytest.mark.parametrize(
        "mode",
        [
            SamplingMode.All,
            SamplingMode.CpuOnly,
            SamplingMode.GilOnly,
        ],
    )
    def test_profiler_with_mode(self, mode: SamplingMode) -> None:
        """Test that profiler accepts different sampling modes."""
        # WHEN

        profiler = Profiler(os.getpid(), mode=mode)

        # THEN

        if mode == SamplingMode.All:
            expected_mode_name = "All"
        elif mode == SamplingMode.CpuOnly:
            expected_mode_name = "CpuOnly"
        else:
            expected_mode_name = "GilOnly"
        assert isinstance(profiler, Profiler)
        assert (
            repr(profiler)
            == f"Profiler(pid={os.getpid()}, mode={expected_mode_name}, native=False, blocking=False)"
        )

    def test_profiler_sample(self) -> None:
        """Test that profiler.sample() returns valid thread data."""
        # GIVEN

        profiler = Profiler(os.getpid())

        # WHEN

        sample = profiler.sample()

        # THEN

        assert type(sample) is list
        assert len(sample) >= 1, "Expected at least one thread in sample"

        thread = sample[0]
        assert isinstance(thread.id, int)
        assert thread.id > 0

        status_fields = [
            "has_gil",
            "on_cpu",
            "cpu_unknown",
            "gil_requested",
            "has_exception",
            "in_gc",
        ]
        status_values = tuple(getattr(thread, field) for field in status_fields)
        assert len(status_values) == len(status_fields)
        assert all(type(value) is bool for value in status_values)

        frame_thread = next(
            (candidate for candidate in sample if candidate.frames), None
        )
        assert frame_thread is not None, (
            "Expected at least one thread with Python frames"
        )
        frames = frame_thread.frames
        assert type(frames) is list

        frame = frames[0]
        assert isinstance(frame.function, str)
        assert len(frame.function) > 0
        assert isinstance(frame.file, str)
        assert len(frame.file) > 0
        assert isinstance(frame.line, int)
        assert frame.line > 0
        assert type(frame.is_native) is bool

    def test_profiler_native_attach_to_self_raises_permission_error(self) -> None:
        """Native self-profiling should surface a structured permission error."""
        if sys.platform != "linux":
            pytest.skip("Linux-specific ptrace permission test")

        with pytest.raises(
            PermissionError, match="blocked ptrace on the process's own PID"
        ):
            Profiler(os.getpid(), native=True)

    def test_profiler_invalid_pid(self) -> None:
        """Test that profiler raises exception for nonexistent PID."""
        # GIVEN
        # WHEN/THEN

        with pytest.raises(RuntimeError, match="failed to attach to target process"):
            Profiler(999999999)

    def test_profiler_non_python_pid(self, tmp_path: Path) -> None:
        """Test that profiler raises exception for non-Python process."""
        # GIVEN

        with managed_subprocess(
            [str(build_native_sleep_fixture(tmp_path)), "30"]
        ) as proc:
            # WHEN/THEN

            try:
                Profiler(proc.pid)
            except PermissionError:
                pytest.skip(
                    "Cannot attach to non-Python process due to OS security restrictions"
                )
            except (ValueError, RuntimeError):
                pass
            else:
                pytest.fail("Expected ValueError or RuntimeError")

    def test_profiler_python_version(self) -> None:
        """Test getting Python version from profiler."""
        # GIVEN

        profiler = Profiler(os.getpid())

        # WHEN

        major, minor, micro = profiler.python_version()

        # THEN

        assert major == sys.version_info.major
        assert minor == sys.version_info.minor
        assert micro == sys.version_info.micro

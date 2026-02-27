"""Tests for the chronon profiler extension."""

import os
import sys
import time
from pathlib import Path
from typing import Generator

import pytest

import chronon
from chronon import (
    Frame,
    Profile,
    Profiler,
    Sample,
    SamplingMode,
    open,
    profile_process,
    profile_self,
    stream_process,
    stream_self,
    is_python_process,
    read_profile,
)

from .helpers import (
    AnyPopen,
    profile_process_blocking,
    spawn_test_subprocess,
)

class TestProfilePidAndReadProfile:
    """Integration tests for profile_process and read_profile."""

    @pytest.fixture
    def target_process(self) -> Generator[AnyPopen, None, None]:
        """Start a target Python process."""
        script = """
def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)

_test_sock.sendall(b"working")
while True:
    fib(25)
"""
        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            yield subproc.process

    def test_profile_process_basic(self, target_process: AnyPopen, tmp_path: Path) -> None:
        """Test profiling a subprocess."""
        # GIVEN

        output_path = tmp_path / "profile.bin"

        # WHEN

        sample_count = profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # THEN

        assert sample_count > 0
        assert output_path.exists()
        assert output_path.stat().st_size > 0
        assert read_profile(str(output_path)).sample_count == sample_count

    def test_profile_process_with_mode(
        self, target_process: AnyPopen, tmp_path: Path
    ) -> None:
        """Test profiling with different modes."""
        # GIVEN

        output_path = tmp_path / "profile.bin"

        # WHEN

        sample_count = profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.3,
            sample_interval_us=10000,
            mode=SamplingMode.All,
        )

        # THEN

        assert sample_count > 0

    def test_profile_process_invalid_args(self) -> None:
        """Test that profile_process validates arguments."""
        # GIVEN
        # WHEN/THEN

        with pytest.raises(RuntimeError, match="attach failed|Failed to attach to process"):
            profile_process_blocking(999999999, "/tmp/test.bin", duration_secs=0.1)

        with pytest.raises(
            ValueError, match="duration_secs must be a finite positive number"
        ):
            profile_process_blocking(os.getpid(), "/tmp/test.bin", duration_secs=-1)

        with pytest.raises(ValueError, match="sample_interval_us must be greater than zero"):
            profile_process_blocking(os.getpid(), "/tmp/test.bin", duration_secs=0.1, sample_interval_us=0)

    def test_read_profile(self, target_process: AnyPopen, tmp_path: Path) -> None:
        """Test reading a profile file."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))

        # THEN

        assert type(profile) is Profile
        assert profile.sample_count > 0
        assert profile.sample_interval_us == 10000
        assert len(profile) == profile.sample_count

    def test_profile_samples_access(
        self, target_process: AnyPopen, tmp_path: Path
    ) -> None:
        """Test accessing profile samples via iteration."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.3,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        samples = list(profile)

        # THEN

        assert len(samples) == profile.sample_count
        for sample in samples:
            assert type(sample) is Sample
            assert type(sample.thread_id) is int
            assert type(sample.timestamp_us) is int

    def test_profile_python_version(
        self, target_process: AnyPopen, tmp_path: Path
    ) -> None:
        """Test that Python version is captured."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.3,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        major, minor, micro = profile.python_version

        # THEN

        assert major == sys.version_info.major
        assert minor == sys.version_info.minor
        assert micro == sys.version_info.micro

    def test_profile_samples(self, target_process: AnyPopen, tmp_path: Path) -> None:
        """Test accessing samples from profile."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        samples = list(profile)

        # THEN

        assert len(samples) == profile.sample_count

        sample = samples[0]
        assert type(sample) is Sample
        assert type(sample.thread_id) is int
        assert sample.thread_id > 0
        assert type(sample.timestamp_us) is int
        assert sample.timestamp_us > 0
        assert type(sample.has_gil) is bool
        assert type(sample.on_cpu) is bool
        assert type(sample.cpu_unknown) is bool
        assert type(sample.gil_requested) is bool
        assert type(sample.has_exception) is bool
        assert type(sample.in_gc) is bool

        if len(samples) > 1:
            for i in range(1, len(samples)):
                assert samples[i].timestamp_us >= samples[i - 1].timestamp_us

        assert len(sample) == len(list(sample))
        assert type(len(sample)) is int

    def test_profile_frames(self, target_process: AnyPopen, tmp_path: Path) -> None:
        """Test accessing frames from samples."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )
        profile = read_profile(str(output_path))
        samples = list(profile)

        # WHEN

        sample_with_frames = None
        for sample in samples:
            if len(sample) > 0:
                sample_with_frames = sample
                break

        # THEN

        assert sample_with_frames is not None

        frame = sample_with_frames[0]
        assert type(frame) is Frame
        assert type(frame.file) is str
        assert frame.file != ""
        assert type(frame.function) is str
        assert frame.function != ""
        assert type(frame.line) is int
        assert frame.line > 0

        assert frame.end_line is None or type(frame.end_line) is int
        assert frame.column is None or type(frame.column) is int
        assert frame.end_column is None or type(frame.end_column) is int
        assert frame.opcode is None or type(frame.opcode) is int

        if frame.end_line is not None:
            assert frame.end_line >= frame.line
        if frame.column is not None:
            assert frame.column >= 0
        if frame.end_column is not None:
            assert frame.end_column >= 0

    def test_profile_heatmap_data(self, target_process: AnyPopen, tmp_path: Path) -> None:
        """Test single-pass heatmap payload API."""
        output_path = tmp_path / "profile.bin"
        profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )
        profile = read_profile(str(output_path))
        payload = profile._heatmap_data(__file__)

        assert payload.runtime_stats.total_samples > 0
        assert payload.runtime_stats.total_samples == profile.sample_count
        assert type(payload.cumulative_line_times) is dict
        assert type(payload.self_line_times) is dict
        assert type(payload.opcode_stats) is list
        assert type(payload.collapsed_stacks) is list

    def test_profile_repr(self, target_process: AnyPopen, tmp_path: Path) -> None:
        """Test Profile repr."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_process_blocking(
            target_process.pid,
            str(output_path),
            duration_secs=0.3,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        repr_str = repr(profile)

        # THEN

        major, minor, micro = profile.python_version
        assert (
            repr_str
            == f"Profile(python={major}.{minor}.{micro}, "
            f"samples={profile.sample_count}, interval={profile.sample_interval_us}us)"
        )


class TestReadProfileErrors:
    """Test error handling for read_profile."""

    def test_read_nonexistent_file(self, tmp_path: Path) -> None:
        """Test that reading nonexistent file raises IOError."""
        # GIVEN

        nonexistent_path = str(tmp_path / "nonexistent.bin")

        # WHEN/THEN

        with pytest.raises(OSError, match=r"^Profile I/O error:"):
            read_profile(nonexistent_path)

    def test_read_invalid_file(self, tmp_path: Path) -> None:
        """Test that reading invalid file raises IOError."""
        # GIVEN

        invalid_file = tmp_path / "invalid.bin"
        invalid_file.write_bytes(b"not a valid profile")

        # WHEN/THEN

        with pytest.raises(OSError, match=r"^Profile I/O error:"):
            read_profile(str(invalid_file))

    def test_read_empty_file(self, tmp_path: Path) -> None:
        """Test that reading empty file raises IOError."""
        # GIVEN

        empty_file = tmp_path / "empty.bin"
        empty_file.write_bytes(b"")

        # WHEN/THEN

        with pytest.raises(OSError, match=r"^Profile I/O error:"):
            read_profile(str(empty_file))

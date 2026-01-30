"""Tests for the chronon profiler extension."""

import os
import subprocess
import sys
import time

import pytest

import chronon
from chronon import (
    Frame,
    Profile,
    Profiler,
    Sample,
    SamplingMode,
    is_python_process,
    profile_pid,
    read_profile,
)

from .helpers import managed_subprocess, SHORT_TIMEOUT


class TestImports:
    """Test that all public API is importable."""

    def test_module_version(self):
        """Test that module has a version attribute."""
        # GIVEN/WHEN/THEN

        assert hasattr(chronon, "__version__")
        assert isinstance(chronon.__version__, str)
        assert chronon.__version__ == "0.1.0"

    def test_public_api(self):
        """Test that all expected public API symbols are available."""
        # GIVEN

        expected_api = [
            "Profiler", "SamplingMode", "profile_pid", "is_python_process",
            "Profile", "Sample", "Frame", "read_profile"
        ]

        # WHEN/THEN

        for api_name in expected_api:
            assert hasattr(chronon, api_name)


class TestSamplingMode:
    """Test SamplingMode enum."""

    @pytest.mark.parametrize("mode,expected_value", [
        (SamplingMode.All, 0),
        (SamplingMode.CpuOnly, 1),
        (SamplingMode.GilOnly, 2),
        (SamplingMode.Exception, 3),
    ])
    def test_sampling_mode_values(self, mode, expected_value):
        """Test that SamplingMode has expected numeric values."""
        # GIVEN/WHEN/THEN

        assert mode == expected_value

    def test_sampling_mode_comparison(self):
        """Test that SamplingMode values can be compared."""
        # GIVEN/WHEN/THEN

        assert SamplingMode.All == SamplingMode.All
        assert SamplingMode.All != SamplingMode.CpuOnly

    @pytest.mark.parametrize("member", ["All", "CpuOnly", "GilOnly", "Exception"])
    def test_sampling_mode_member_exists(self, member):
        """Test that SamplingMode member exists."""
        # GIVEN/WHEN/THEN

        assert hasattr(SamplingMode, member)


class TestIsPythonProcess:
    """Test is_python_process function."""

    def test_current_process_is_python(self):
        """Test that current process is correctly identified as Python."""
        # WHEN

        result = is_python_process(os.getpid())

        # THEN

        assert result

    def test_nonexistent_pid(self):
        """Test that nonexistent PID returns False."""
        # WHEN

        result = is_python_process(999999999)

        # THEN

        assert not result

    def test_non_python_process(self):
        """Test that non-Python process returns False."""
        # GIVEN

        with managed_subprocess(["sleep", "10"]) as proc:
            # WHEN

            result = is_python_process(proc.pid)

            # THEN

            assert not result


class TestProfiler:
    """Test Profiler class."""

    def test_profiler_attach_to_self(self):
        """Test that profiler can attach to current process."""
        # WHEN

        profiler = Profiler(os.getpid())

        # THEN

        assert profiler

    @pytest.mark.parametrize("mode", [
        SamplingMode.All,
        SamplingMode.CpuOnly,
        SamplingMode.GilOnly,
    ])
    def test_profiler_with_mode(self, mode):
        """Test that profiler accepts different sampling modes."""
        # WHEN

        profiler = Profiler(os.getpid(), mode=mode)

        # THEN

        assert profiler

    def test_profiler_sample(self):
        """Test that profiler.sample() returns valid thread data."""
        # GIVEN

        profiler = Profiler(os.getpid())

        # WHEN

        sample = profiler.sample()

        # THEN

        assert isinstance(sample, list)
        assert len(sample) > 0

        thread = sample[0]
        assert "id" in thread
        assert isinstance(thread["id"], int)
        assert thread["id"] > 0

        status_fields = [
            "has_gil", "on_cpu", "cpu_unknown", "gil_requested",
            "has_exception", "in_gc"
        ]
        for field in status_fields:
            assert field in thread
            assert isinstance(thread[field], bool)

        assert "frames" in thread
        frames = thread["frames"]
        assert isinstance(frames, list)

        if len(frames) > 0:
            frame = frames[0]
            assert "function" in frame
            assert isinstance(frame["function"], str)
            assert len(frame["function"]) > 0
            assert "file" in frame
            assert isinstance(frame["file"], str)
            assert len(frame["file"]) > 0
            assert "line" in frame
            assert isinstance(frame["line"], int)
            assert frame["line"] > 0
            assert "is_native" in frame
            assert isinstance(frame["is_native"], bool)

    def test_profiler_invalid_pid(self):
        """Test that profiler raises exception for nonexistent PID."""
        # GIVEN/WHEN/THEN

        with pytest.raises(Exception):
            Profiler(999999999)

    def test_profiler_non_python_pid(self):
        """Test that profiler raises exception for non-Python process."""
        # GIVEN

        with managed_subprocess(["sleep", "10"]) as proc:
            # WHEN/THEN

            with pytest.raises(Exception):
                Profiler(proc.pid)

    def test_profiler_python_version(self):
        """Test getting Python version from profiler."""
        # GIVEN

        profiler = Profiler(os.getpid())

        # WHEN

        major, minor, micro = profiler.python_version()

        # THEN

        assert major == sys.version_info.major
        assert minor == sys.version_info.minor
        assert micro == sys.version_info.micro


class TestProfilePidAndReadProfile:
    """Integration tests for profile_pid and read_profile."""

    @pytest.fixture
    def target_script(self, tmp_path):
        """Create a target Python script that runs for a while."""
        script = tmp_path / "target.py"
        script.write_text("""
import time

def fib(n):
    if n < 2:
        return n
    return fib(n - 1) + fib(n - 2)

def main():
    while True:
        fib(25)
        time.sleep(0.01)

if __name__ == "__main__":
    main()
""")
        return script

    @pytest.fixture
    def target_process(self, target_script):
        """Start a target Python process."""
        proc = subprocess.Popen(
            [sys.executable, str(target_script)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        time.sleep(0.5)
        yield proc
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=SHORT_TIMEOUT)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=SHORT_TIMEOUT)

    def test_profile_pid_basic(self, target_process, tmp_path):
        """Test profiling a subprocess."""
        # GIVEN

        output_path = tmp_path / "profile.bin"

        # WHEN

        sample_count = profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # THEN

        assert sample_count > 0
        assert output_path.exists()
        assert output_path.stat().st_size > 0

    def test_profile_pid_with_mode(self, target_process, tmp_path):
        """Test profiling with different modes."""
        # GIVEN

        output_path = tmp_path / "profile.bin"

        # WHEN

        sample_count = profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.3,
            sample_interval_us=10000,
            mode=SamplingMode.All,
        )

        # THEN

        assert sample_count > 0

    def test_profile_pid_invalid_args(self):
        """Test that profile_pid validates arguments."""
        # GIVEN/WHEN/THEN

        with pytest.raises(Exception):
            profile_pid(999999999, "/tmp/test.bin", duration_secs=0.1)

        with pytest.raises(BaseException):
            profile_pid(os.getpid(), "/tmp/test.bin", duration_secs=-1)

    def test_read_profile(self, target_process, tmp_path):
        """Test reading a profile file."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))

        # THEN

        assert isinstance(profile, Profile)
        assert profile.sample_count > 0
        assert profile.sample_interval_us == 10000
        assert len(profile) == profile.sample_count

    def test_profile_samples_access(self, target_process, tmp_path):
        """Test accessing profile samples via samples() method."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.3,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        samples = profile.samples()

        # THEN

        assert len(samples) == profile.sample_count
        for sample in samples:
            assert hasattr(sample, 'frames')

    def test_profile_python_version(self, target_process, tmp_path):
        """Test that Python version is captured."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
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

    def test_profile_samples(self, target_process, tmp_path):
        """Test accessing samples from profile."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        samples = profile.samples()

        # THEN

        assert len(samples) > 0

        sample = samples[0]
        assert isinstance(sample, Sample)
        assert isinstance(sample.thread_id, int)
        assert sample.thread_id > 0
        assert isinstance(sample.timestamp_us, int)
        assert sample.timestamp_us > 0
        assert isinstance(sample.has_gil, bool)
        assert isinstance(sample.on_cpu, bool)
        assert isinstance(sample.cpu_unknown, bool)
        assert isinstance(sample.gil_requested, bool)
        assert isinstance(sample.has_exception, bool)
        assert isinstance(sample.in_gc, bool)

        if len(samples) > 1:
            for i in range(1, len(samples)):
                assert samples[i].timestamp_us >= samples[i - 1].timestamp_us

        assert len(sample) == len(sample.frames)
        assert isinstance(len(sample), int)

    def test_profile_frames(self, target_process, tmp_path):
        """Test accessing frames from samples."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )
        profile = read_profile(str(output_path))
        samples = profile.samples()

        # WHEN

        sample_with_frames = None
        for sample in samples:
            if len(sample.frames) > 0:
                sample_with_frames = sample
                break

        # THEN

        assert sample_with_frames

        frame = sample_with_frames.frames[0]
        assert isinstance(frame, Frame)
        assert isinstance(frame.file, str)
        assert len(frame.file) > 0
        assert isinstance(frame.function, str)
        assert len(frame.function) > 0
        assert isinstance(frame.line, int)
        assert frame.line > 0

        assert frame.end_line is None or isinstance(frame.end_line, int)
        assert frame.column is None or isinstance(frame.column, int)
        assert frame.end_column is None or isinstance(frame.end_column, int)
        assert frame.opcode is None or isinstance(frame.opcode, int)

        if frame.end_line is not None:
            assert frame.end_line >= frame.line
        if frame.column is not None:
            assert frame.column >= 0
        if frame.end_column is not None:
            assert frame.end_column >= 0

    def test_profile_line_times(self, target_process, tmp_path):
        """Test line_times aggregation (cumulative time)."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        line_times = profile.line_times()

        # THEN

        assert isinstance(line_times, dict)
        assert len(line_times) > 0

        for key, value in line_times.items():
            file, line = key
            assert isinstance(file, str)
            assert len(file) > 0
            assert isinstance(line, int)
            assert line > 0
            assert isinstance(value, int)
            assert value > 0
            assert value % profile.sample_interval_us == 0

    def test_profile_line_self_times(self, target_process, tmp_path):
        """Test line_self_times aggregation (self time only)."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        line_self_times = profile.line_self_times()

        # THEN

        assert isinstance(line_self_times, dict)
        assert len(line_self_times) > 0

        for key, value in line_self_times.items():
            file, line = key
            assert isinstance(file, str)
            assert len(file) > 0
            assert isinstance(line, int)
            assert line > 0
            assert isinstance(value, int)
            assert value > 0
            assert value % profile.sample_interval_us == 0

        line_times = profile.line_times()
        for key in line_self_times:
            if key in line_times:
                assert line_self_times[key] <= line_times[key]

    def test_profile_function_times(self, target_process, tmp_path):
        """Test function_times aggregation."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        func_times = profile.function_times()

        # THEN

        assert isinstance(func_times, dict)
        assert len(func_times) > 0

        for key, value in func_times.items():
            file, func, line = key
            assert isinstance(file, str)
            assert len(file) > 0
            assert isinstance(func, str)
            assert len(func) > 0
            assert isinstance(line, int)
            assert line > 0
            assert isinstance(value, int)
            assert value > 0

    def test_profile_collapsed_stacks(self, target_process, tmp_path):
        """Test collapsed_stacks for flamegraph."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        stacks = profile.collapsed_stacks()

        # THEN

        assert isinstance(stacks, dict)
        assert len(stacks) > 0

        total_count = 0
        for stack_str, count in stacks.items():
            assert isinstance(stack_str, str)
            assert isinstance(count, int)
            assert count > 0
            total_count += count

            if stack_str:
                frames = stack_str.split(";")
                for frame_str in frames:
                    assert "(" in frame_str and ")" in frame_str
                    assert ":" in frame_str
                    paren_idx = frame_str.rfind("(")
                    func_part = frame_str[:paren_idx].strip()
                    loc_part = frame_str[paren_idx + 1 : -1]
                    assert len(func_part) > 0
                    assert ":" in loc_part
                    file_part, line_part = loc_part.rsplit(":", 1)
                    assert len(file_part) > 0
                    int(line_part)

        assert total_count == profile.sample_count

    def test_profile_runtime_stats(self, target_process, tmp_path):
        """Test runtime_stats aggregation."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        stats = profile.runtime_stats()

        # THEN

        assert isinstance(stats, dict)

        expected_keys = [
            "total_samples", "gil_held", "gil_requested", "on_cpu",
            "cpu_unknown", "has_exception", "gc_samples"
        ]
        for key in expected_keys:
            assert key in stats

        assert stats["total_samples"] > 0
        assert stats["total_samples"] == profile.sample_count

        for key in expected_keys:
            assert stats[key] >= 0

        for key in ["gil_held", "gil_requested", "on_cpu", "cpu_unknown",
                    "has_exception", "gc_samples"]:
            assert stats[key] <= stats["total_samples"]

    def test_profile_total_duration(self, target_process, tmp_path):
        """Test total_duration_us calculation."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.5,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        duration = profile.total_duration_us()

        # THEN

        expected_duration = profile.sample_count * profile.sample_interval_us
        assert duration > 0
        assert duration == expected_duration

    def test_profile_repr(self, target_process, tmp_path):
        """Test Profile repr."""
        # GIVEN

        output_path = tmp_path / "profile.bin"
        profile_pid(
            target_process.pid,
            str(output_path),
            duration_secs=0.3,
            sample_interval_us=10000,
        )

        # WHEN

        profile = read_profile(str(output_path))
        repr_str = repr(profile)

        # THEN

        assert "Profile" in repr_str
        assert "samples=" in repr_str
        assert "interval=" in repr_str


class TestReadProfileErrors:
    """Test error handling for read_profile."""

    def test_read_nonexistent_file(self, tmp_path):
        """Test that reading nonexistent file raises IOError."""
        # GIVEN

        nonexistent_path = str(tmp_path / "nonexistent.bin")

        # WHEN/THEN

        with pytest.raises(IOError):
            read_profile(nonexistent_path)

    def test_read_invalid_file(self, tmp_path):
        """Test that reading invalid file raises IOError."""
        # GIVEN

        invalid_file = tmp_path / "invalid.bin"
        invalid_file.write_bytes(b"not a valid profile")

        # WHEN/THEN

        with pytest.raises(IOError):
            read_profile(str(invalid_file))

    def test_read_empty_file(self, tmp_path):
        """Test that reading empty file raises IOError."""
        # GIVEN

        empty_file = tmp_path / "empty.bin"
        empty_file.write_bytes(b"")

        # WHEN/THEN

        with pytest.raises(IOError):
            read_profile(str(empty_file))


class TestFrameRepr:
    """Test Frame string representations."""

    def test_frame_repr_and_str(self, tmp_path):
        """Test Frame __repr__ and __str__ methods."""
        # GIVEN

        script = tmp_path / "simple.py"
        script.write_text("""
import time
def work():
    x = sum(range(10000))
    return x

while True:
    work()
    time.sleep(0.01)
""")

        # WHEN

        with managed_subprocess(
            [sys.executable, str(script)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ) as proc:
            time.sleep(0.5)

            output_path = tmp_path / "profile.bin"
            profile_pid(proc.pid, str(output_path), duration_secs=0.3)
            profile = read_profile(str(output_path))

            found_frame = False
            for sample in profile.samples():
                for frame in sample.frames:
                    repr_str = repr(frame)
                    str_str = str(frame)

                    # THEN

                    assert "Frame" in repr_str
                    assert frame.function in str_str
                    found_frame = True
                    break
                if found_frame:
                    break

            assert found_frame


class TestSampleRepr:
    """Test Sample string representations."""

    def test_sample_repr(self, tmp_path):
        """Test Sample __repr__ method."""
        # GIVEN

        script = tmp_path / "simple.py"
        script.write_text("import time\nwhile True: time.sleep(0.01)")

        # WHEN

        with managed_subprocess(
            [sys.executable, str(script)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ) as proc:
            time.sleep(0.5)

            output_path = tmp_path / "profile.bin"
            profile_pid(proc.pid, str(output_path), duration_secs=0.2)
            profile = read_profile(str(output_path))

            sample = profile.samples()[0]
            repr_str = repr(sample)

            # THEN

            assert len(profile.samples()) > 0
            assert "Sample" in repr_str
            assert "thread=" in repr_str
            assert "frames=" in repr_str


class TestEdgeCases:
    """Test edge cases and error conditions."""

    def test_sample_with_empty_frames(self, tmp_path):
        """Test handling of samples with no frames (edge case)."""
        # GIVEN

        script = tmp_path / "simple.py"
        script.write_text("import time\nwhile True: time.sleep(0.01)")

        # WHEN

        with managed_subprocess(
            [sys.executable, str(script)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ) as proc:
            time.sleep(0.5)

            output_path = tmp_path / "profile.bin"
            profile_pid(proc.pid, str(output_path), duration_secs=0.2)
            profile = read_profile(str(output_path))

            # THEN

            for sample in profile.samples():
                assert isinstance(sample.frames, list)
                assert len(sample) == len(sample.frames)

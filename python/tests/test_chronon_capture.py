"""Tests for the chronon profiler extension."""

import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Generator

import pytest

import chronon
from chronon import (
    Frame,
    JobState,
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
    SHORT_TIMEOUT,
    profile_process_blocking,
    spawn_test_subprocess,
)

class TestProcessCaptureAPI:
    """Test non-blocking process capture and stream APIs."""

    def test_profile_process_non_blocking(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_async.bin"
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            job = profile_process(
                proc.pid,
                str(output_path),
                duration_secs=0.3,
                sample_interval_us=10000,
            )

            assert job.pid == proc.pid
            _ = job.poll()

            result = job.wait(timeout=5.0)
            assert result.sample_count > 0
            assert result.sample_count == read_profile(str(output_path)).sample_count
            assert Path(result.output_path) == output_path
            assert Path(result.output_path).exists()
            assert output_path.exists()

    def test_profile_process_wait_rejects_invalid_timeout(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_invalid_timeout.bin"
        job = profile_process(
            os.getpid(),
            str(output_path),
            duration_secs=0.1,
            sample_interval_us=10000,
        )

        with pytest.raises(
            ValueError, match="timeout must be a finite non-negative number"
        ):
            job.wait(timeout=-1.0)

        with pytest.raises(
            ValueError, match="timeout must be a finite non-negative number"
        ):
            job.wait(timeout=float("nan"))

        with pytest.raises(
            ValueError, match="timeout must be a finite non-negative number"
        ):
            job.wait(timeout=1e100)

        try:
            job.wait(timeout=1.0)
        except Exception:
            pass

    def test_profile_process_rejects_overflow_duration(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_overflow_duration.bin"
        with pytest.raises(
            ValueError, match="duration_secs must be a finite positive number"
        ):
            profile_process(
                999999999,
                str(output_path),
                duration_secs=1e100,
                sample_interval_us=10000,
            )

    def test_profile_self_context(self, tmp_path: Path) -> None:
        output_path = tmp_path / "self_profile.bin"
        with profile_self(str(output_path), interval_us=10000):
            deadline = time.monotonic() + 0.2
            while time.monotonic() < deadline:
                _ = sum(range(50000))

        assert output_path.exists()
        profile = read_profile(str(output_path))
        assert profile.sample_count > 0
        assert profile.sample_count == len(profile)

    def test_profile_process_cancel_marks_cancelled_and_returns_result(
        self, tmp_path: Path
    ) -> None:
        output_path = tmp_path / "profile_cancelled.bin"
        job = profile_process(
            os.getpid(),
            str(output_path),
            duration_secs=2.0,
            sample_interval_us=10_000,
        )
        time.sleep(0.05)
        job.cancel()

        result = job.wait(timeout=5.0)

        assert job.poll() == JobState.Cancelled
        assert result.sample_count == read_profile(str(output_path)).sample_count
        assert Path(result.output_path).exists()

    def test_stream_process_records(self, tmp_path: Path) -> None:
        first_frame: Frame | None = None
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            last_timestamp = 0
            with stream_process(
                proc.pid,
                sample_interval_us=10000,
                duration_secs=0.2,
            ) as records:
                for record in records:
                    assert record.timestamp_us > 0
                    assert record.timestamp_us >= last_timestamp
                    last_timestamp = record.timestamp_us
                    assert type(record.threads) is list
                    if record.threads:
                        first_thread = record.threads[0]
                        if first_thread.frames:
                            first_frame = first_thread.frames[0]
                            break

        assert first_frame is not None
        assert type(first_frame.file) is str
        assert type(first_frame.function) is str
        assert first_frame.file != ""
        assert first_frame.function != ""

    def test_stream_process_reuses_frame_strings(self, tmp_path: Path) -> None:
        file_names: set[str] = set()
        function_names: set[str] = set()
        frame_count = 0

        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            with stream_process(
                proc.pid,
                sample_interval_us=10000,
                duration_secs=0.3,
            ) as records:
                for record in records:
                    if not record.threads:
                        continue
                    for thread in record.threads:
                        for frame in thread.frames:
                            frame_count += 1
                            file_names.add(frame.file)
                            function_names.add(frame.function)
                    if frame_count >= 30:
                        break

        assert frame_count > 0
        assert len(file_names) < frame_count
        assert len(function_names) < frame_count

    def test_stream_process_next_after_exhaustion(self, tmp_path: Path) -> None:
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            with stream_process(
                proc.pid,
                sample_interval_us=10000,
                duration_secs=0.1,
            ) as records:
                # Exhaust the iterator.
                for _ in records:
                    pass

                # Exhausted iterators must keep raising StopIteration.
                with pytest.raises(StopIteration):
                    next(records)
                with pytest.raises(StopIteration):
                    next(records)

    def test_stream_process_rejects_overflow_duration(self) -> None:
        with pytest.raises(
            ValueError, match="duration_secs must be a finite positive number"
        ):
            stream_process(
                os.getpid(),
                sample_interval_us=10000,
                duration_secs=1e100,
            )

    def test_open_profile_heatmap_data(self, tmp_path: Path) -> None:
        output_path = tmp_path / "aggregate_profile.bin"
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            sample_count = profile_process_blocking(
                proc.pid,
                str(output_path),
                duration_secs=0.2,
                sample_interval_us=10000,
            )
        assert sample_count > 0

        profile = open(str(output_path))
        payload = profile._heatmap_data(__file__)
        assert payload.runtime_stats.total_samples == sample_count
        assert isinstance(payload.collapsed_stacks, list)

    def test_snapshot_during_profiling(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_snap.bin"
        snapshot_path = tmp_path / "snap_explicit.bin"
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            job = profile_process(
                proc.pid,
                str(output_path),
                duration_secs=2.0,
                sample_interval_us=10000,
            )
            # Let some samples accumulate.
            time.sleep(0.3)
            result_path = job.snapshot(str(snapshot_path))
            assert Path(result_path) == snapshot_path
            assert snapshot_path.exists()
            snap_profile = read_profile(str(snapshot_path))
            assert snap_profile.sample_count > 0

            job.cancel()
            job.wait(timeout=5.0)

    def test_snapshot_auto_filename(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_auto.bin"
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            job = profile_process(
                proc.pid,
                str(output_path),
                duration_secs=2.0,
                sample_interval_us=10000,
            )
            time.sleep(0.3)
            path1 = job.snapshot()
            path2 = job.snapshot()
            assert Path(path1).exists()
            assert Path(path2).exists()
            assert path1 != path2
            assert "001" in str(path1)
            assert "002" in str(path2)

            job.cancel()
            job.wait(timeout=5.0)

    def test_snapshot_after_done(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_done.bin"
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            job = profile_process(
                proc.pid,
                str(output_path),
                duration_secs=0.2,
                sample_interval_us=10000,
            )
            job.wait(timeout=5.0)

            with pytest.raises(RuntimeError, match="no longer running"):
                job.snapshot()

    def test_multiple_snapshots(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_multi.bin"
        snap1 = tmp_path / "snap1.bin"
        snap2 = tmp_path / "snap2.bin"
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            proc = subproc.process
            job = profile_process(
                proc.pid,
                str(output_path),
                duration_secs=2.0,
                sample_interval_us=10000,
            )
            time.sleep(0.3)
            job.snapshot(str(snap1))
            time.sleep(0.1)
            job.snapshot(str(snap2))

            assert snap1.exists()
            assert snap2.exists()
            p1 = read_profile(str(snap1))
            p2 = read_profile(str(snap2))
            assert p1.sample_count > 0
            assert p2.sample_count >= p1.sample_count

            job.cancel()
            job.wait(timeout=5.0)

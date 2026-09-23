"""Tests for the chronon profiler extension."""

import inspect
import os
import sys
import time
from pathlib import Path

import pytest

import chronon
from chronon import (
    profile_process,
    profile_self,
    read_profile,
    stream_process,
)
from chronon.types import FrameSnapshot, JobState

from .helpers import (
    profile_process_blocking,
    spawn_test_subprocess,
)


class TestProcessCaptureAPI:
    """Test non-blocking process capture and stream APIs."""

    def test_profile_process_default_duration(self) -> None:
        parameters = inspect.signature(profile_process).parameters

        assert parameters["duration_secs"].default == 5.0
        assert parameters["compression"].default is True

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

            result = job.wait()
            assert result.sample_count > 0
            assert result.sample_count == read_profile(str(output_path)).sample_count
            assert Path(result.output_path) == output_path
            assert Path(result.output_path).exists()
            assert int.from_bytes(output_path.read_bytes()[52:56], "little") == 1

    def test_profile_process_can_disable_compression(self, tmp_path: Path) -> None:
        output_path = tmp_path / "profile_uncompressed.bin"
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            profile_process(
                subproc.process.pid,
                output_path,
                duration_secs=0.1,
                sample_interval_us=10_000,
                compression=False,
            ).wait()

        assert int.from_bytes(output_path.read_bytes()[52:56], "little") == 0

    @pytest.mark.skipif(
        sys.platform != "linux", reason="requires non-UTF-8 filesystem paths"
    )
    def test_profile_process_preserves_non_utf8_output_path(
        self, tmp_path: Path
    ) -> None:
        output_bytes = os.fsencode(tmp_path) + b"/profile-\xff.bin"
        output_path = os.fsdecode(output_bytes)
        with spawn_test_subprocess(
            '_test_sock.sendall(b"working")\nwhile True:\n    pass\n',
            wait_for_working=True,
        ) as subproc:
            result = profile_process(
                subproc.process.pid,
                output_path,
                duration_secs=0.1,
                sample_interval_us=10_000,
            ).wait()

        assert os.fsencode(result.output_path) == output_bytes
        assert os.path.exists(output_bytes)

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
        except Exception:  # noqa: S110, BLE001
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

    def test_profile_process_reports_attach_failure_before_returning(
        self, tmp_path: Path
    ) -> None:
        output_path = tmp_path / "profile_missing_process.bin"

        with pytest.raises(RuntimeError, match="failed to attach to target process"):
            profile_process(999999999, output_path, duration_secs=0.1)

        assert not output_path.exists()

    def test_profile_self_context(self, tmp_path: Path) -> None:
        output_path = tmp_path / "self_profile.bin"
        context = profile_self(str(output_path), interval_us=10000)
        with context:
            deadline = time.monotonic() + 0.2
            while time.monotonic() < deadline:
                _ = sum(range(50000))

        assert output_path.exists()
        profile = read_profile(str(output_path))
        assert profile.sample_count > 0
        assert profile.sample_count == len(profile)
        assert context.result.sample_count == profile.sample_count

    @pytest.mark.parametrize(
        ("duration_secs", "wait_timeout", "job_done", "cancel_calls"),
        [(None, 10.0, False, 1), (2.0, 7.0, True, 0)],
    )
    def test_profile_self_owns_job_lifecycle(
        self,
        monkeypatch: pytest.MonkeyPatch,
        duration_secs: float | None,
        wait_timeout: float,
        job_done: bool,
        cancel_calls: int,
    ) -> None:
        result = object()

        class FakeJob:
            def __init__(self) -> None:
                self.done = job_done
                self.cancel_calls = 0
                self.wait_timeouts: list[float] = []

            def cancel(self) -> None:
                self.cancel_calls += 1
                self.done = True

            def wait(self, timeout: float) -> object:
                self.wait_timeouts.append(timeout)
                return result

        job = FakeJob()
        captured: dict[str, object] = {}

        def fake_profile_process(*args: object, **kwargs: object) -> FakeJob:
            captured["args"] = args
            captured.update(kwargs)
            return job

        monkeypatch.setattr(chronon, "profile_process", fake_profile_process)

        context = chronon.profile_self("profile.bin", duration_secs=duration_secs)
        with context as entered_job:
            assert entered_job is job

        assert captured["duration_secs"] == duration_secs
        assert captured["compression"] is True
        assert job.cancel_calls == cancel_calls
        assert job.wait_timeouts == [wait_timeout]
        assert context.result is result

    def test_profile_process_without_duration_runs_until_cancelled(
        self, tmp_path: Path
    ) -> None:
        output_path = tmp_path / "profile_cancelled.bin"
        job = profile_process(
            os.getpid(),
            str(output_path),
            duration_secs=None,
            sample_interval_us=10_000,
        )
        time.sleep(0.05)
        job.cancel()

        result = job.wait(timeout=5.0)

        assert job.poll() == JobState.Cancelled
        assert result.sample_count == read_profile(str(output_path)).sample_count
        assert Path(result.output_path).exists()

    def test_stream_process_records(self, tmp_path: Path) -> None:
        first_frame: FrameSnapshot | None = None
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

        profile = read_profile(str(output_path))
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


def _own_thread_names() -> set[str]:
    task_dir = Path("/proc/self/task")
    names: set[str] = set()
    for task in task_dir.iterdir():
        try:
            names.add((task / "comm").read_text().strip())
        except OSError:
            continue
    return names


def _wait_for_own_thread_name(name: str, timeout: float = 5.0) -> set[str]:
    # A worker names itself from inside the new thread, so poll until it has.
    deadline = time.monotonic() + timeout
    while True:
        names = _own_thread_names()
        if name in names or time.monotonic() >= deadline:
            return names
        time.sleep(0.001)


class TestWorkerSetupContract:
    """Pin argument validation and thread naming of background workers."""

    @pytest.mark.parametrize("pid", [0, -1])
    def test_invalid_pid_is_rejected_synchronously(
        self, tmp_path: Path, pid: int
    ) -> None:
        output_path = tmp_path / "invalid_pid.bin"
        with pytest.raises(ValueError, match="^pid must be a positive integer$"):
            profile_process(pid, output_path)
        with pytest.raises(ValueError, match="^pid must be a positive integer$"):
            stream_process(pid)
        with pytest.raises(ValueError, match="^pid must be a positive integer$"):
            chronon.types.Profiler(pid)
        assert not output_path.exists()

    def test_zero_sample_interval_is_rejected_synchronously(
        self, tmp_path: Path
    ) -> None:
        output_path = tmp_path / "zero_interval.bin"
        message = "^sample_interval_us must be greater than zero$"
        with pytest.raises(ValueError, match=message):
            profile_process(os.getpid(), output_path, sample_interval_us=0)
        with pytest.raises(ValueError, match=message):
            stream_process(os.getpid(), sample_interval_us=0)
        assert not output_path.exists()

    @pytest.mark.skipif(
        not sys.platform.startswith("linux"), reason="reads /proc/self/task"
    )
    def test_worker_thread_names(self, tmp_path: Path) -> None:
        # Linux truncates thread names to 15 bytes.
        with stream_process(os.getpid(), sample_interval_us=10000):
            assert "chronon-stream-" in _wait_for_own_thread_name("chronon-stream-")
        output_path = tmp_path / "thread_names.bin"
        with profile_self(output_path, interval_us=10000):
            assert "chronon-profile" in _wait_for_own_thread_name("chronon-profile")

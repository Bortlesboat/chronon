"""Tests for the chronon profiler extension."""

import operator
from pathlib import Path

import pytest

from chronon import read_profile
from chronon.types import Frame, Sample

from .helpers import profile_process_blocking, spawn_test_subprocess


class TestFrameRepr:
    """Test Frame string representations."""

    def test_frame_repr_and_str(self, tmp_path: Path) -> None:
        """Test Frame __repr__ and __str__ methods."""
        # GIVEN

        script = """
def work():
    x = sum(range(10000))
    return x

_test_sock.sendall(b"working")
while True:
    work()
"""

        # WHEN

        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            proc = subproc.process

            output_path = tmp_path / "profile.bin"
            profile_process_blocking(proc.pid, str(output_path), duration_secs=0.3)
            profile = read_profile(str(output_path))

            sampled_frame: Frame | None = None
            sampled_sample: Sample | None = None
            for sample in profile:
                for frame in sample:
                    repr_str = repr(frame)
                    str_str = str(frame)

                    # THEN

                    assert str_str == f"{frame.function} ({frame.file}:{frame.line})"
                    assert (
                        repr_str
                        == f"Frame({frame.function} at {frame.file}:{frame.line})"
                    )
                    sampled_frame = frame
                    sampled_sample = sample
                    break
                if sampled_frame is not None:
                    break

            assert sampled_frame is not None
            assert sampled_sample is not None

            # Equality, hashing, extraction, indexing, and iterator behavior are
            # Python API contracts, not implementation details.
            same_frame = sampled_sample[0]
            assert sampled_frame == same_frame
            assert {sampled_frame: "value"}[same_frame] == "value"
            assert sampled_sample[-1] == list(sampled_sample)[-1]
            with pytest.raises(IndexError):
                _ = sampled_sample[len(sampled_sample)]
            with pytest.raises(IndexError):
                _ = sampled_sample[-len(sampled_sample) - 1]

            frame_iter = iter(sampled_sample)
            assert iter(frame_iter) is frame_iter
            assert operator.length_hint(frame_iter) == len(sampled_sample)
            next(frame_iter)
            assert operator.length_hint(frame_iter) == len(sampled_sample) - 1

            profile_iter = iter(profile)
            assert iter(profile_iter) is profile_iter
            assert operator.length_hint(profile_iter) == len(profile)
            first_sample = next(profile_iter)
            assert first_sample == next(iter(profile))
            assert operator.length_hint(profile_iter) == len(profile) - 1

            expected_frames = list(first_sample)
            retained_iter = iter(first_sample)
            del first_sample
            assert list(retained_iter) == expected_frames
            assert operator.length_hint(retained_iter) == 0
            for _ in range(2):
                with pytest.raises(StopIteration):
                    next(retained_iter)

            assert isinstance(same_frame.function, str)
            assert isinstance(same_frame.file, str)
            assert isinstance(same_frame.line, int)


class TestSampleRepr:
    """Test Sample string representations."""

    def test_sample_repr(self, tmp_path: Path) -> None:
        """Test Sample __repr__ method."""
        # GIVEN

        script = '_test_sock.sendall(b"working")\nwhile True:\n    pass\n'

        # WHEN

        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            proc = subproc.process

            output_path = tmp_path / "profile.bin"
            profile_process_blocking(proc.pid, str(output_path), duration_secs=0.2)
            profile = read_profile(str(output_path))

            sample = next(iter(profile))
            repr_str = repr(sample)

            # THEN

            assert len(profile) == profile.sample_count
            assert len(profile) > 0
            assert (
                repr_str == "Sample("
                f"thread={sample.thread_id}, "
                f"frames={len(sample)}, "
                f"has_gil={sample.has_gil}, "
                f"on_cpu={sample.on_cpu}, "
                f"cpu_unknown={sample.cpu_unknown}, "
                f"gil_requested={sample.gil_requested}, "
                f"has_exception={sample.has_exception}, "
                f"in_gc={sample.in_gc})"
            )

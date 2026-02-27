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
            for sample in profile:
                for frame in sample:
                    repr_str = repr(frame)
                    str_str = str(frame)

                    # THEN

                    assert repr_str.startswith("Frame(")
                    assert str_str == f"{frame.function} ({frame.file}:{frame.line})"
                    assert repr_str == f"Frame({frame.function} at {frame.file}:{frame.line})"
                    sampled_frame = frame
                    break
                if sampled_frame is not None:
                    break

            assert sampled_frame is not None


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
                repr_str
                == "Sample("
                f"thread={sample.thread_id}, "
                f"frames={len(sample)}, "
                f"has_gil={sample.has_gil}, "
                f"on_cpu={sample.on_cpu}, "
                f"cpu_unknown={sample.cpu_unknown}, "
                f"gil_requested={sample.gil_requested}, "
                f"has_exception={sample.has_exception}, "
                f"in_gc={sample.in_gc})"
            )


class TestEdgeCases:
    """Test edge cases and error conditions."""

    def test_sample_with_empty_frames(self, tmp_path: Path) -> None:
        """Test handling of samples with no frames (edge case)."""
        # GIVEN

        script = '_test_sock.sendall(b"working")\nwhile True:\n    pass\n'

        # WHEN

        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            proc = subproc.process

            output_path = tmp_path / "profile.bin"
            profile_process_blocking(proc.pid, str(output_path), duration_secs=0.2)
            profile = read_profile(str(output_path))

            # THEN

            for sample in profile:
                assert len(sample) == len(list(sample))

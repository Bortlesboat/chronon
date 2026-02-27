"""Chronon public Python API."""

from __future__ import annotations

from importlib.metadata import PackageNotFoundError, version
import os
import warnings
from os import PathLike
from typing import Any

from chronon._native import (
    CollapsedStack,
    Frame,
    FrameIter,
    FrameSnapshot,
    HeatmapData,
    JobState,
    LineOpcodeStat,
    OpcodePosition,
    ProcessRecordStream,
    Profile,
    ProfileRunResult,
    ProfileProcessJob,
    Profiler,
    Sample,
    SampleIter,
    SampleRecord,
    SamplingMode,
    ThreadSnapshot,
    RuntimeStats,
    is_python_process,
    profile_process,
    read_profile,
    stream_process,
)

# Backward-compatible aliases: StreamFrameSnapshot and StreamThreadSnapshot
# were merged into FrameSnapshot and ThreadSnapshot.
StreamFrameSnapshot = FrameSnapshot
StreamThreadSnapshot = ThreadSnapshot


def open(path: str | PathLike[str]) -> Profile:
    return read_profile(path)


class _ProfileSelfContext:
    def __init__(
        self,
        output: str | PathLike[str],
        *,
        interval_us: int = 1000,
        mode: SamplingMode = SamplingMode.All,
        native: bool = False,
        blocking: bool = False,
        opcodes: bool = False,
    ) -> None:
        self._output = output
        self._interval_us = interval_us
        self._mode = mode
        self._native = native
        self._blocking = blocking
        self._opcodes = opcodes
        self._job: ProfileProcessJob | None = None

    def __enter__(self) -> ProfileProcessJob:
        # Use a very long duration and stop explicitly on __exit__.
        self._job = profile_process(
            os.getpid(),
            self._output,
            duration_secs=24.0 * 60.0 * 60.0,
            sample_interval_us=self._interval_us,
            mode=self._mode,
            native=self._native,
            blocking=self._blocking,
            opcodes=self._opcodes,
        )
        return self._job

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._job is None:
            return
        self._job.cancel()
        try:
            self._job.wait(timeout=10.0)
        except Exception as wait_exc:
            if exc_type is None:
                raise
            warnings.warn(
                f"chronon: profile_self cleanup failed: {wait_exc}",
                RuntimeWarning,
                stacklevel=2,
            )


def profile_self(
    output: str | PathLike[str],
    *,
    interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
) -> _ProfileSelfContext:
    return _ProfileSelfContext(
        output,
        interval_us=interval_us,
        mode=mode,
        native=native,
        blocking=blocking,
        opcodes=opcodes,
    )


def stream_self(
    *,
    interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    duration_secs: float | None = None,
) -> ProcessRecordStream:
    return stream_process(
        os.getpid(),
        sample_interval_us=interval_us,
        mode=mode,
        native=native,
        blocking=blocking,
        opcodes=opcodes,
        duration_secs=duration_secs,
    )


__all__ = [
    "Profiler",
    "SamplingMode",
    "JobState",
    "ProfileProcessJob",
    "ProfileRunResult",
    "ProcessRecordStream",
    "SampleRecord",
    "StreamFrameSnapshot",
    "StreamThreadSnapshot",
    "profile_process",
    "profile_self",
    "stream_process",
    "stream_self",
    "is_python_process",
    "Profile",
    "HeatmapData",
    "RuntimeStats",
    "CollapsedStack",
    "LineOpcodeStat",
    "OpcodePosition",
    "Sample",
    "SampleIter",
    "Frame",
    "FrameIter",
    "FrameSnapshot",
    "ThreadSnapshot",
    "read_profile",
    "open",
]

try:
    __version__ = version("chronon")
except PackageNotFoundError:
    __version__ = "0.0.0+local"


def load_ipython_extension(ipython: Any) -> None:
    from chronon.jupyter import load_ipython_extension as _load

    _load(ipython)


def unload_ipython_extension(ipython: Any) -> None:
    from chronon.jupyter import unload_ipython_extension as _unload

    _unload(ipython)

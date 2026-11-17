"""Chronon public Python API."""

from __future__ import annotations

import atexit
import os
import warnings
import weakref
from importlib.metadata import PackageNotFoundError, version
from os import PathLike
from typing import Any

from . import types
from ._native import is_python_process, read_profile, stream_process
from ._native import profile_process as _profile_process

_PROFILE_SELF_WAIT_TIMEOUT_SECS = 10.0
_PROFILE_SELF_DURATION_GRACE_SECS = 5.0
_live_jobs: weakref.WeakSet[types.ProfileProcessJob] = weakref.WeakSet()
os.register_at_fork(after_in_child=_live_jobs.clear)


@atexit.register
def _finish_live_jobs() -> None:
    for job in list(_live_jobs):
        try:
            if not job.done:
                job.cancel()
            job.wait(timeout=_PROFILE_SELF_WAIT_TIMEOUT_SECS)
        except Exception as exc:
            warnings.warn(f"chronon: profile job cleanup failed: {exc}", RuntimeWarning)


def profile_process(
    pid: int,
    output_path: str | PathLike[str],
    duration_secs: float | None = 5.0,
    sample_interval_us: int = 1000,
    mode: types.SamplingMode = types.SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    compression: bool = True,
    subinterpreters: bool = False,
) -> types.ProfileProcessJob:
    job = _profile_process(
        pid,
        output_path,
        duration_secs,
        sample_interval_us,
        mode,
        native,
        blocking,
        opcodes,
        compression,
        subinterpreters,
    )
    _live_jobs.add(job)
    return job


def open(path: str | PathLike[str]) -> types.Profile:
    return read_profile(path)


class _ProfileSelfContext:
    def __init__(
        self,
        output: str | PathLike[str],
        *,
        interval_us: int = 1000,
        mode: types.SamplingMode = types.SamplingMode.All,
        native: bool = False,
        blocking: bool = False,
        opcodes: bool = False,
        subinterpreters: bool = False,
        compression: bool = True,
        duration_secs: float | None = None,
    ) -> None:
        self._output = output
        self._interval_us = interval_us
        self._mode = mode
        self._native = native
        self._blocking = blocking
        self._opcodes = opcodes
        self._subinterpreters = subinterpreters
        self._compression = compression
        self._duration_secs = duration_secs
        self._job: types.ProfileProcessJob | None = None
        self._result: types.ProfileRunResult | None = None

    def __enter__(self) -> types.ProfileProcessJob:
        self._result = None
        self._job = profile_process(
            os.getpid(),
            self._output,
            duration_secs=self._duration_secs,
            sample_interval_us=self._interval_us,
            mode=self._mode,
            native=self._native,
            blocking=self._blocking,
            opcodes=self._opcodes,
            subinterpreters=self._subinterpreters,
            compression=self._compression,
        )
        return self._job

    def __exit__(
        self,
        exc_type: types._ExcType,  # noqa: PYI036
        exc: types._ExcVal,  # noqa: PYI036
        tb: types._ExcTb,  # noqa: PYI036
    ) -> None:
        if self._job is None:
            return
        wait_timeout = (
            _PROFILE_SELF_WAIT_TIMEOUT_SECS
            if self._duration_secs is None
            else self._duration_secs + _PROFILE_SELF_DURATION_GRACE_SECS
        )
        try:
            if not self._job.done:
                self._job.cancel()
            self._result = self._job.wait(timeout=wait_timeout)
        except Exception as wait_exc:
            if exc_type is None:
                raise
            warnings.warn(
                f"chronon: profile_self cleanup failed: {wait_exc}",
                RuntimeWarning,
                stacklevel=2,
            )

    @property
    def result(self) -> types.ProfileRunResult:
        if self._result is None:
            raise RuntimeError("profile_self has not completed")
        return self._result


def profile_self(
    output: str | PathLike[str],
    *,
    interval_us: int = 1000,
    mode: types.SamplingMode = types.SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    subinterpreters: bool = False,
    compression: bool = True,
    duration_secs: float | None = None,
) -> _ProfileSelfContext:
    """Profile this process until the context exits or the duration elapses.

    The context yields the job and exposes its completed result after exit.
    """
    return _ProfileSelfContext(
        output,
        interval_us=interval_us,
        mode=mode,
        native=native,
        blocking=blocking,
        opcodes=opcodes,
        subinterpreters=subinterpreters,
        compression=compression,
        duration_secs=duration_secs,
    )


def stream_self(
    *,
    interval_us: int = 1000,
    mode: types.SamplingMode = types.SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    subinterpreters: bool = False,
    duration_secs: float | None = None,
) -> types.ProcessRecordStream:
    return stream_process(
        os.getpid(),
        sample_interval_us=interval_us,
        mode=mode,
        native=native,
        blocking=blocking,
        opcodes=opcodes,
        subinterpreters=subinterpreters,
        duration_secs=duration_secs,
    )


__all__ = [
    "is_python_process",
    "open",
    "profile_process",
    "profile_self",
    "read_profile",
    "stream_process",
    "stream_self",
    "types",
]

try:
    __version__ = version("chronon-profiler")
except PackageNotFoundError:
    __version__ = "0.0.0+local"


def load_ipython_extension(ipython: Any) -> None:
    from chronon.jupyter import load_ipython_extension as _load

    _load(ipython)


def unload_ipython_extension(ipython: Any) -> None:
    from chronon.jupyter import unload_ipython_extension as _unload

    _unload(ipython)

"""Type stubs for the chronon._native extension module."""

from __future__ import annotations

from os import PathLike
from typing import Any, TypeAlias

from chronon.types import ProcessRecordStream, Profile, ProfileProcessJob, SamplingMode

PathLikeStr: TypeAlias = str | PathLike[str]
types: Any

def profile_process(
    pid: int,
    output_path: PathLikeStr,
    duration_secs: float | None = 5.0,
    sample_interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    compression: bool = True,
) -> ProfileProcessJob: ...
def stream_process(
    pid: int,
    sample_interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    duration_secs: float | None = None,
) -> ProcessRecordStream: ...
def is_python_process(pid: int) -> bool: ...
def read_profile(path: PathLikeStr) -> Profile: ...

"""Type stubs for the chronon._native extension module."""

from os import PathLike
from typing import Any

from chronon.types import ProcessRecordStream, Profile, ProfileProcessJob, SamplingMode

type PathLikeStr = str | PathLike[str]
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
    subinterpreters: bool = False,
) -> ProfileProcessJob: ...
def stream_process(
    pid: int,
    sample_interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
    duration_secs: float | None = None,
    subinterpreters: bool = False,
) -> ProcessRecordStream: ...
def is_python_process(pid: int) -> bool: ...
def read_profile(path: PathLikeStr) -> Profile: ...

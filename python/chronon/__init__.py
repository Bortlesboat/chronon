"""
Chronon - High-performance Python profiler.

This module provides a sampling profiler for Python processes with
support for remote process profiling and Jupyter notebook integration.

Example:
    >>> import chronon
    >>>
    >>> # Profile a running process
    >>> count = chronon.profile_pid(12345, "/tmp/profile.bin", duration_secs=5.0)
    >>>
    >>> # Read and analyze the profile
    >>> profile = chronon.read_profile("/tmp/profile.bin")
    >>> print(f"Collected {profile.sample_count} samples")
    >>>
    >>> # Get timing data per line
    >>> for (file, line), time_us in profile.line_times().items():
    ...     print(f"{file}:{line} - {time_us}us")

For Jupyter integration:
    >>> %load_ext chronon
    >>> %%profile
    >>> def fib(n):
    ...     if n < 2: return n
    ...     return fib(n-1) + fib(n-2)
    >>> fib(30)
"""

from chronon._native import (
    # Profiling API
    Profiler,
    ProfilePidOptions,
    SamplingMode,
    profile_pid as _native_profile_pid,
    is_python_process,
    # Reader API
    Profile,
    Sample,
    Frame,
    read_profile,
)
from os import PathLike


def profile_pid(
    pid: int,
    output_path: str | PathLike[str],
    duration_secs: float = 5.0,
    sample_interval_us: int = 1000,
    mode: SamplingMode = SamplingMode.All,
    native: bool = False,
    blocking: bool = False,
    opcodes: bool = False,
) -> int:
    """Profile a running Python process and save results to a binary file.

    Attaches to the specified process, collects stack samples at regular
    intervals for the specified duration, then writes results to disk.

    Args:
        pid: Process ID of the target Python process.
        output_path: Path where the binary profile file will be written.
        duration_secs: How long to profile in seconds (default: 5.0).
        sample_interval_us: Interval between samples in microseconds (default: 1000).
        mode: Filtering mode for which samples to collect (default: All).
        native: Enable native (C extension) stack unwinding (default: False).
        blocking: Use blocking mode for atomic sampling (default: False).
        opcodes: Capture bytecode opcode for each frame (default: False).

    Returns:
        Number of samples successfully collected.
    """
    options = ProfilePidOptions(
        duration_secs=duration_secs,
        sample_interval_us=sample_interval_us,
        mode=mode,
        native=native,
        blocking=blocking,
        opcodes=opcodes,
    )
    return _native_profile_pid(pid, output_path, options)
from chronon._types import (
    LiveFrameDict,
    LiveThreadDict,
    RuntimeStatsDict,
    OpcodePositionsDict,
)

__all__ = [
    # Profiling API
    "Profiler",
    "ProfilePidOptions",
    "SamplingMode",
    "profile_pid",
    "is_python_process",
    # Reader API
    "Profile",
    "Sample",
    "Frame",
    "read_profile",
    # Type definitions
    "LiveFrameDict",
    "LiveThreadDict",
    "RuntimeStatsDict",
    "OpcodePositionsDict",
    # Jupyter integration
    "load_ipython_extension",
]

__version__ = "0.1.0"


def load_ipython_extension(ipython):
    """Load the %%profile magic command for Jupyter notebooks."""
    from chronon.jupyter import ProfileMagic
    ipython.register_magics(ProfileMagic)


def unload_ipython_extension(ipython):
    """Unload the extension."""
    pass

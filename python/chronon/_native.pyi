"""Type stubs for chronon._native module.

This module provides Python bindings for the Chronon profiler, a low-overhead
sampling profiler for Python applications. It supports both live profiling
(attaching to running processes) and offline profile analysis.
"""

from typing import Dict, List, Tuple, Optional, TypedDict
from enum import IntEnum
from os import PathLike


class LiveFrameDict(TypedDict):
    """Stack frame from a live profiler sample.

    Attributes:
        function: Name of the function being executed.
        file: Source file path where the function is defined.
        line: Current line number within the function.
        is_native: True if this is a native (C extension) frame.
    """

    function: str
    file: str
    line: int
    is_native: bool


class LiveThreadDict(TypedDict):
    """Thread state snapshot from a live profiler sample.

    Attributes:
        id: OS thread ID.
        has_gil: True if this thread currently holds the GIL.
        on_cpu: True if this thread is currently running on a CPU core.
        cpu_unknown: True if CPU state could not be determined.
        gil_requested: True if this thread is waiting to acquire the GIL.
        has_exception: True if an exception is currently being handled.
        in_gc: True if the garbage collector is running in this thread.
        frames: Stack frames for this thread, innermost (leaf) first.
    """

    id: int
    has_gil: bool
    on_cpu: bool
    cpu_unknown: bool
    gil_requested: bool
    has_exception: bool
    in_gc: bool
    frames: List[LiveFrameDict]


class RuntimeStatsDict(TypedDict):
    """Aggregated runtime statistics from a profile.

    Attributes:
        total_samples: Total number of samples collected.
        gil_held: Number of samples where the GIL was held.
        gil_requested: Number of samples where a thread was waiting for the GIL.
        on_cpu: Number of samples where the thread was on-CPU.
        cpu_unknown: Number of samples where CPU state was unknown.
        has_exception: Number of samples during exception handling.
        gc_samples: Number of samples during garbage collection.
    """

    total_samples: int
    gil_held: int
    gil_requested: int
    on_cpu: int
    cpu_unknown: int
    has_exception: int
    gc_samples: int


# Type alias for opcode position data:
# Maps line -> opcode -> (total_count, {(column, end_column): count})
OpcodePositionsDict = Dict[int, Dict[int, Tuple[int, Dict[Tuple[int, int], int]]]]


class SamplingMode(IntEnum):
    """Filtering mode for which samples to collect.

    Attributes:
        All: Collect all samples regardless of thread state.
        CpuOnly: Only collect samples when threads are on-CPU.
        GilOnly: Only collect samples when threads hold the GIL.
        Exception: Only collect samples during exception handling.
    """

    All = 0
    CpuOnly = 1
    GilOnly = 2
    Exception = 3


class Frame:
    """A single stack frame from a recorded profile.

    Represents one level in the call stack at the time a sample was taken.
    Frames are ordered innermost (leaf/currently executing) first.
    """

    @property
    def file(self) -> str:
        """Source file path where this frame's code is defined."""
        ...

    @property
    def function(self) -> str:
        """Name of the function being executed in this frame."""
        ...

    @property
    def line(self) -> int:
        """Line number being executed (1-indexed)."""
        ...

    @property
    def end_line(self) -> Optional[int]:
        """End line of the current statement, or None if unavailable."""
        ...

    @property
    def column(self) -> Optional[int]:
        """Column offset in UTF-8 bytes (0-indexed), or None if unavailable."""
        ...

    @property
    def end_column(self) -> Optional[int]:
        """End column offset in UTF-8 bytes, or None if unavailable."""
        ...

    @property
    def opcode(self) -> Optional[int]:
        """Python bytecode opcode (0-254), or None if not captured.

        Only available when opcodes=True was passed to profile_pid().
        """
        ...

    def __repr__(self) -> str: ...
    def __str__(self) -> str: ...


class Sample:
    """A single profiling sample capturing thread state at one point in time.

    Each sample represents a snapshot of one thread's state, including its
    call stack and runtime status flags.
    """

    @property
    def thread_id(self) -> int:
        """OS thread ID that this sample was taken from."""
        ...

    @property
    def timestamp_us(self) -> int:
        """Timestamp in microseconds since profile start."""
        ...

    @property
    def has_gil(self) -> bool:
        """True if this thread held the GIL when sampled."""
        ...

    @property
    def on_cpu(self) -> bool:
        """True if this thread was running on a CPU core when sampled."""
        ...

    @property
    def cpu_unknown(self) -> bool:
        """True if CPU state could not be determined for this sample."""
        ...

    @property
    def gil_requested(self) -> bool:
        """True if this thread was waiting to acquire the GIL."""
        ...

    @property
    def has_exception(self) -> bool:
        """True if an exception was being handled when sampled."""
        ...

    @property
    def in_gc(self) -> bool:
        """True if garbage collection was running when sampled."""
        ...

    @property
    def frames(self) -> List[Frame]:
        """Stack frames at sample time, innermost (leaf) first."""
        ...

    def __len__(self) -> int:
        """Returns the number of frames in this sample's stack."""
        ...

    def __repr__(self) -> str: ...


class Profile:
    """A complete profile loaded from a binary file.

    Contains all samples collected during a profiling session, along with
    metadata and methods for aggregating the data in various ways.
    """

    @property
    def python_version(self) -> Tuple[int, int, int]:
        """Python version of the profiled process as (major, minor, micro)."""
        ...

    @property
    def start_timestamp_us(self) -> int:
        """Unix timestamp in microseconds when profiling started."""
        ...

    @property
    def sample_interval_us(self) -> int:
        """Configured interval between samples in microseconds."""
        ...

    @property
    def sample_count(self) -> int:
        """Total number of samples in this profile."""
        ...

    def samples(self) -> List[Sample]:
        """Get all samples as a list, ordered by timestamp."""
        ...

    def line_times(self) -> Dict[Tuple[str, int], int]:
        """Aggregate cumulative time spent per source location.

        Cumulative time counts ALL frames in the stack - if a function appears
        anywhere in the call stack when a sample is taken, it gets counted.
        This shows total time including time spent in callees.

        Returns:
            Dict mapping (file_path, line_number) to time in microseconds.
        """
        ...

    def line_self_times(self) -> Dict[Tuple[str, int], int]:
        """Aggregate self time spent per source location.

        Self time counts ONLY the top frame (leaf) of each sample. This shows
        time spent directly executing code at that location, excluding callees.

        Returns:
            Dict mapping (file_path, line_number) to time in microseconds.
        """
        ...

    def function_times(self) -> Dict[Tuple[str, str, int], int]:
        """Aggregate cumulative time spent per function.

        Returns:
            Dict mapping (file_path, function_name, start_line) to time in microseconds.
        """
        ...

    def collapsed_stacks(self) -> Dict[str, int]:
        """Generate collapsed stack format for flamegraph tools.

        Each unique stack trace is represented as a semicolon-separated string
        of frames in the format "function (file:line)".

        Returns:
            Dict mapping stack string to sample count.
        """
        ...

    def runtime_stats(self) -> RuntimeStatsDict:
        """Aggregate runtime statistics across all samples.

        Returns:
            Dict with counts for GIL held, on-CPU, exceptions, GC, etc.
        """
        ...

    def opcode_counts(self) -> Dict[Tuple[str, int, int], int]:
        """Count bytecode opcodes across all frames.

        Only available when opcodes=True was passed to profile_pid().

        Returns:
            Dict mapping (file_path, line_number, opcode) to count.
        """
        ...

    def opcode_self_counts(self) -> Dict[Tuple[str, int, int], int]:
        """Count bytecode opcodes in leaf frames only.

        Only counts the topmost (currently executing) frame of each sample.
        Only available when opcodes=True was passed to profile_pid().

        Returns:
            Dict mapping (file_path, line_number, opcode) to count.
        """
        ...

    def opcode_positions(
        self, source_file: str, match_basename: bool = False
    ) -> OpcodePositionsDict:
        """Get detailed opcode position data for a specific source file.

        Provides fine-grained data including column positions for each opcode.
        Only available when opcodes=True was passed to profile_pid().

        Args:
            source_file: Path to the source file to analyze.
            match_basename: If True, match by filename only (ignoring directory).

        Returns:
            Nested dict: line -> opcode -> (total_count, {(col, end_col): count})
        """
        ...

    def has_opcodes(self) -> bool:
        """Check if this profile contains opcode-level data."""
        ...

    def total_duration_us(self) -> int:
        """Total profiling duration in microseconds (sample_count * interval)."""
        ...

    def __len__(self) -> int:
        """Returns sample_count."""
        ...

    def __repr__(self) -> str: ...


class Profiler:
    """Live profiler for attaching to and sampling running Python processes.

    Attaches to a target process by PID and allows taking samples on-demand.
    Unlike profile_pid(), this gives you control over when samples are taken.

    Example:
        >>> profiler = Profiler(pid=12345)
        >>> while should_continue:
        ...     threads = profiler.sample()
        ...     for thread in threads:
        ...         print(f"Thread {thread['id']}: {len(thread['frames'])} frames")
    """

    def __init__(
        self,
        pid: int,
        native: bool = False,
        mode: SamplingMode = SamplingMode.All,
        blocking: bool = False,
    ) -> None:
        """Attach to a Python process for live profiling.

        Args:
            pid: Process ID of the target Python process.
            native: Enable native (C extension) stack unwinding.
            mode: Filtering mode for which threads/states to sample.
            blocking: Use blocking mode for more accurate but intrusive sampling.

        Raises:
            RuntimeError: If the process doesn't exist or isn't a Python process.
        """
        ...

    def sample(self) -> List[LiveThreadDict]:
        """Take a single sample of all threads in the target process.

        Returns:
            List of thread state dictionaries, one per active thread.
            Each contains thread ID, status flags, and stack frames.
        """
        ...

    def python_version(self) -> Tuple[int, int, int]:
        """Get the Python version of the attached process.

        Returns:
            Tuple of (major, minor, micro) version numbers.
        """
        ...


class ProfilePidOptions:
    """Optional settings for profile_pid.

    Attributes:
        duration_secs: How long to profile in seconds (default: 5.0).
        sample_interval_us: Interval between samples in microseconds (default: 1000).
        mode: Filtering mode for which samples to collect (default: All).
        native: Enable native (C extension) stack unwinding (default: False).
        blocking: Use blocking mode for atomic sampling (default: False).
        opcodes: Capture bytecode opcode for each frame (default: False).
    """

    def __init__(
        self,
        duration_secs: float = 5.0,
        sample_interval_us: int = 1000,
        mode: SamplingMode = SamplingMode.All,
        native: bool = False,
        blocking: bool = False,
        opcodes: bool = False,
    ) -> None: ...

    @property
    def duration_secs(self) -> float: ...
    @property
    def sample_interval_us(self) -> int: ...
    @property
    def mode(self) -> SamplingMode: ...
    @property
    def native(self) -> bool: ...
    @property
    def blocking(self) -> bool: ...
    @property
    def opcodes(self) -> bool: ...


def profile_pid(
    pid: int,
    output_path: str | PathLike[str],
    options: Optional[ProfilePidOptions] = None,
) -> int:
    """Profile a running Python process and save results to a binary file.

    Attaches to the specified process, collects stack samples at regular
    intervals for the specified duration, then writes results to disk.

    Args:
        pid: Process ID of the target Python process.
        output_path: Path where the binary profile file will be written.
        options: Profiling options. If None, uses defaults.

    Returns:
        Number of samples successfully collected.

    Raises:
        RuntimeError: If the process doesn't exist or isn't a Python process.
        IOError: If the output file cannot be written.
    """
    ...


def read_profile(path: str | PathLike[str]) -> Profile:
    """Load a profile from a binary file created by profile_pid().

    Args:
        path: Path to the binary profile file.

    Returns:
        Profile object containing all samples and metadata.

    Raises:
        IOError: If the file doesn't exist or is invalid.
    """
    ...


def is_python_process(pid: int) -> bool:
    """Check if a process ID corresponds to a Python interpreter.

    Args:
        pid: Process ID to check.

    Returns:
        True if the process exists and is running Python, False otherwise.
    """
    ...

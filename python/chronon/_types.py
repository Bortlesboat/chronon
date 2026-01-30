"""Type definitions for chronon profiler.

These TypedDicts can be used for type annotations when working with
the profiler's dictionary-based APIs.

Example:
    from chronon import Profiler
    from chronon._types import LiveThreadDict

    def process_threads(threads: list[LiveThreadDict]) -> None:
        for t in threads:
            print(f"Thread {t['id']}: {len(t['frames'])} frames")

    profiler = Profiler(pid)
    process_threads(profiler.sample())
"""

from typing import Dict, List, Tuple, TypedDict


class LiveFrameDict(TypedDict):
    """Stack frame from a live profiler sample."""

    function: str
    file: str
    line: int
    is_native: bool


class LiveThreadDict(TypedDict):
    """Thread state snapshot from a live profiler sample."""

    id: int
    has_gil: bool
    on_cpu: bool
    cpu_unknown: bool
    gil_requested: bool
    has_exception: bool
    in_gc: bool
    frames: List[LiveFrameDict]


class RuntimeStatsDict(TypedDict):
    """Aggregated runtime statistics from a profile."""

    total_samples: int
    gil_held: int
    gil_requested: int
    on_cpu: int
    cpu_unknown: int
    has_exception: int
    gc_samples: int


# Type alias for opcode position data:
# line -> opcode -> (total_count, {(column, end_column): count})
OpcodePositionsDict = Dict[int, Dict[int, Tuple[int, Dict[Tuple[int, int], int]]]]

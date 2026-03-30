"""Chronon public type namespace."""

from __future__ import annotations

from importlib import import_module
from typing import Any

_native: Any = import_module("chronon._native")
_types = _native.types

SamplingMode = _types.SamplingMode
JobState = _types.JobState
FrameSnapshot = _types.FrameSnapshot
ThreadSnapshot = _types.ThreadSnapshot
ProfileRunResult = _types.ProfileRunResult
ProfileProcessJob = _types.ProfileProcessJob
SampleRecord = _types.SampleRecord
ProcessRecordStream = _types.ProcessRecordStream
Profiler = _types.Profiler
Profile = _types.Profile
Sample = _types.Sample
SampleIter = _types.SampleIter
Frame = _types.Frame
FrameIter = _types.FrameIter
CollapsedStack = _types.CollapsedStack
OpcodePosition = _types.OpcodePosition
LineOpcodeStat = _types.LineOpcodeStat
RuntimeStats = _types.RuntimeStats
HeatmapData = _types.HeatmapData

StreamFrameSnapshot = FrameSnapshot
StreamThreadSnapshot = ThreadSnapshot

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
]

#!/usr/bin/env python3
"""Live profiling example using the Profiler class.

Demonstrates taking individual samples on demand for custom monitoring.
"""
import subprocess
import sys
import time
import chronon

# Launch a target
proc = subprocess.Popen([sys.executable, "api_target.py"])
time.sleep(0.1)

# Attach the live profiler
profiler = chronon.types.Profiler(pid=proc.pid)
version = profiler.python_version()
print(f"Attached to Python {'.'.join(map(str, version))}")

# Take samples at regular intervals
print("\nLive samples:")
for i in range(10):
    try:
        threads = profiler.sample()
    except RuntimeError:
        # Target process exited
        break
    for t in threads:
        top = t.frames[0].function if t.frames else "???"
        flags = []
        if t.has_gil:
            flags.append("GIL")
        if t.on_cpu:
            flags.append("CPU")
        if t.has_exception:
            flags.append("EXC")
        if t.in_gc:
            flags.append("GC")
        state = ", ".join(flags) if flags else "IDLE"
        print(f"  [{i:2d}] thread {t.id} [{state:>8s}] -> {top}")
    time.sleep(0.3)

proc.wait()
print("\nDone.")

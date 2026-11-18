#!/usr/bin/env python3
"""Profile a target script and print a summary report."""

import subprocess
import sys
import time
from collections import Counter

import chronon

# 1. Launch and profile
proc = subprocess.Popen([sys.executable, "api_target.py"])
time.sleep(0.1)

job = chronon.profile_process(
    proc.pid,
    "profile.bin",
    duration_secs=30.0,
    sample_interval_us=1_000,
    mode=chronon.types.SamplingMode.All,
)

# Wait for the target to finish, then cancel profiling
proc.wait()
job.cancel()
result = job.wait(timeout=10.0)
# 2. Load and summarize
profile = chronon.read_profile("profile.bin")
interval_us = profile.sample_interval_us
if interval_us is None:
    raise ValueError("profile has no sample interval")
print(
    f"Profile: {profile.sample_count} samples, "
    f"interval={interval_us}us, "
    f"file={result.output_path}"
)

# 3. Runtime stats
total = profile.sample_count or 1
# SamplingMode.All does not collect CPU state. Use a CLI --mode all capture
# to measure the fraction of samples on CPU.
gil_held = sum(1 for s in profile if s.has_gil)
in_gc = sum(1 for s in profile if s.in_gc)
print(
    f"\nGIL held: {gil_held / total * 100:.0f}%  "
    f"GC: {in_gc / total * 100:.0f}%"
)

# 4. Hottest lines by self time
line_times = Counter()
for sample in profile:
    if len(sample) == 0:
        continue
    leaf = sample[0]
    if "api_target.py" in leaf.file:
        line_times[leaf.line] += interval_us

print("\nTop self-time lines:")
for line, time_us in line_times.most_common(5):
    print(f"  {time_us / 1000:7.1f}ms  api_target.py:{line}")

# 5. Export collapsed stacks for flamegraph tools
stacks = Counter()
for sample in profile:
    if len(sample) == 0:
        continue
    frames = ";".join(
        f"{frame.function} ({frame.file}:{frame.line})"
        for frame in reversed(list(sample))
    )
    stacks[frames] += 1

with open("profile.folded", "w", encoding="utf-8") as f:
    for stack, count in stacks.items():
        f.write(f"{stack} {count}\n")
print(f"\nWrote {len(stacks)} unique stacks to profile.folded")

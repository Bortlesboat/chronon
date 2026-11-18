"""Numba workload for native and perf capture with NUMBA_DEBUGINFO=1."""

import math
import time

from numba import njit


@njit
def accumulate(n):
    total = 0.0
    for i in range(n):
        total += math.sin(i * 0.001)
    return total


if __name__ == "__main__":
    accumulate(1)  # Compile before the timed workload.
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        accumulate(1_000_000)

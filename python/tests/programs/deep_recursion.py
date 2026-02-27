"""Test program for deep recursive stack traces.

This program creates a deep recursive call stack (50 levels) and uses FIFO
synchronization to signal readiness at the deepest level before sleeping.
"""

import sys
import time


def recursive(depth, max_depth, fifo_path):
    if depth >= max_depth:
        with open(fifo_path, "w") as f:
            f.write("ready")
        time.sleep(1000)
    else:
        recursive(depth + 1, max_depth, fifo_path)


fifo = sys.argv[1]
recursive(0, 50, fifo)

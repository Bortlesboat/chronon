"""Test program for deep recursive stack traces.

This program creates a deep recursive call stack (50 levels) and uses FIFO
synchronization to signal readiness at the deepest level before sleeping.

Line numbers for verification:
- recursive function: line 10
- base case check: line 11
- fifo write: line 12
- sleep: line 14
- recursive call: line 16
- initial call: line 20
"""
import sys
import time


def recursive(depth, max_depth, fifo_path):  # line 10
    if depth >= max_depth:  # line 11
        with open(fifo_path, "w") as f:  # line 12
            f.write("ready")
        time.sleep(1000)  # line 14
    else:
        recursive(depth + 1, max_depth, fifo_path)  # line 16


fifo = sys.argv[1]
recursive(0, 50, fifo)  # line 20

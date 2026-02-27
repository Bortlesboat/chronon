"""Test program for single-threaded stack traces.

This program creates a simple call chain (first_func -> second_func -> third_func)
and uses FIFO synchronization to signal readiness before entering a long sleep.
"""

import sys
import time


def first_func():
    second_func()


def second_func():
    third_func()


def third_func():
    fifo = sys.argv[1]
    with open(fifo, "w") as f:
        f.write("ready")
    time.sleep(1000)


first_func()

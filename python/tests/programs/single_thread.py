"""Test program for single-threaded stack traces.

This program creates a simple call chain (first_func -> second_func -> third_func)
and uses FIFO synchronization to signal readiness before entering a long sleep.

Line numbers for verification:
- first_func: line 10
- second_func: line 14
- third_func: line 18
- fifo write: line 20
- sleep: line 22
"""
import sys
import time


def first_func():  # line 10
    second_func()  # line 11


def second_func():  # line 14
    third_func()  # line 15


def third_func():  # line 18
    fifo = sys.argv[1]
    with open(fifo, "w") as f:  # line 20
        f.write("ready")
    time.sleep(1000)  # line 22


first_func()  # line 25

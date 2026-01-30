"""Test program for single-threaded stack traces with GIL-holding busy loop.

This program creates a simple call chain (first_func -> second_func -> third_func)
and uses FIFO synchronization to signal readiness before entering a busy loop
that holds the GIL (sorting operation).

Line numbers for verification:
- first_func: line 11
- second_func: line 15
- third_func: line 19
- fifo write: line 22
- busy loop: line 24
"""
import sys


def first_func():  # line 11
    second_func()  # line 12


def second_func():  # line 15
    third_func()  # line 16


def third_func():  # line 19
    collection = list(range(10000))
    fifo = sys.argv[1]
    with open(fifo, "w") as f:  # line 22
        f.write("ready")
    while True:  # line 24
        sorted(collection, reverse=True)


first_func()  # line 28

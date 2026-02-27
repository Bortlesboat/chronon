"""Test program for single-threaded stack traces with GIL-holding busy loop.

This program creates a simple call chain (first_func -> second_func -> third_func)
and uses FIFO synchronization to signal readiness before entering a busy loop
that holds the GIL (sorting operation).
"""

import sys


def first_func():
    second_func()


def second_func():
    third_func()


def third_func():
    collection = list(range(10000))
    fifo = sys.argv[1]
    with open(fifo, "w") as f:
        f.write("ready")
    while True:
        sorted(collection, reverse=True)


first_func()

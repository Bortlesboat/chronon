"""Test program for multi-threaded stack traces with GIL-holding busy loop.

This program creates a main thread with call chain (first_func -> second_func -> third_func)
that spawns 3 worker threads, each with their own call chain (thread_func_1 -> thread_func_2 -> thread_func_3).
After all threads are active, the main thread enters a GIL-holding busy loop (sorting).
Uses FIFO synchronization to signal readiness when all threads are active.
"""

import sys
import threading
import time

threads_ready = threading.Barrier(4)


def thread_func_1():
    thread_func_2()


def thread_func_2():
    thread_func_3()


def thread_func_3():
    threads_ready.wait()
    time.sleep(1000)


def first_func():
    second_func()


def second_func():
    third_func()


def third_func():
    threads = [threading.Thread(target=thread_func_1) for _ in range(3)]
    for thread in threads:
        thread.start()
    threads_ready.wait()
    fifo = sys.argv[1]
    with open(fifo, "w") as f:
        f.write("ready")
    collection = list(range(10000))
    while True:
        sorted(collection, reverse=True)


first_func()

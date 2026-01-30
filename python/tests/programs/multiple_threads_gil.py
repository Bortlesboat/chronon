"""Test program for multi-threaded stack traces with GIL-holding busy loop.

This program creates a main thread with call chain (first_func -> second_func -> third_func)
that spawns 3 worker threads, each with their own call chain (thread_func_1 -> thread_func_2 -> thread_func_3).
After all threads are active, the main thread enters a GIL-holding busy loop (sorting).
Uses FIFO synchronization to signal readiness when all threads are active.

Line numbers for verification:
Main thread:
- first_func: line 27
- second_func: line 31
- third_func: line 35
- fifo write: line 46
- busy loop: line 49

Worker threads:
- thread_func_1: line 12
- thread_func_2: line 16
- thread_func_3: line 20 (in worker context)
- sleep in thread_func_3: line 23
"""
import sys
import threading
import time

threads_active = 0
threads_lock = threading.Lock()


def thread_func_1():  # line 12
    thread_func_2()  # line 13


def thread_func_2():  # line 16
    thread_func_3()  # line 17


def thread_func_3():  # line 20
    global threads_active
    with threads_lock:
        threads_active += 1  # line 23
    time.sleep(1000)


def first_func():  # line 27
    second_func()  # line 28


def second_func():  # line 31
    third_func()  # line 32


def third_func():  # line 35
    threads = [threading.Thread(target=thread_func_1) for _ in range(3)]
    for thread in threads:
        thread.start()
    # Wait for all threads to signal they're active
    while True:
        with threads_lock:
            if threads_active == 3:
                break
        time.sleep(0.01)
    fifo = sys.argv[1]
    with open(fifo, "w") as f:  # line 46
        f.write("ready")
    collection = list(range(10000))
    while True:  # line 49
        sorted(collection, reverse=True)


first_func()  # line 53

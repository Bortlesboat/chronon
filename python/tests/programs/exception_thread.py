"""Test program for multi-threaded stack traces with exception handling.

This program spawns 2 worker threads:
1. exception_worker: raises and catches an exception, then sleeps
2. normal_worker: performs busy work in a loop

Uses FIFO synchronization to signal readiness when both threads are active.
This tests that stack traces work correctly when exceptions are present.

Line numbers for verification:
- exception_worker: line 16
- raise ValueError: line 19
- except block: line 20
- sleep in exception_worker: line 24
- normal_worker: line 27
- busy loop in normal_worker: line 31
- main: line 35
- fifo write: line 46
"""
import sys
import threading
import time

threads_ready = 0
threads_lock = threading.Lock()


def exception_worker():  # line 16
    global threads_ready
    try:
        raise ValueError("test exception")  # line 19
    except ValueError:  # line 20
        with threads_lock:
            threads_ready += 1
        while True:
            time.sleep(0.1)  # line 24


def normal_worker():  # line 27
    global threads_ready
    with threads_lock:
        threads_ready += 1
    while True:  # line 31
        result = sum(range(1000))


def main():  # line 35
    t1 = threading.Thread(target=exception_worker)
    t2 = threading.Thread(target=normal_worker)
    t1.start()
    t2.start()

    # Wait for both threads to signal they're ready
    while True:
        with threads_lock:
            if threads_ready == 2:
                break
        time.sleep(0.01)

    fifo = sys.argv[1]
    with open(fifo, "w") as f:  # line 49
        f.write("ready")

    t1.join()
    t2.join()


main()  # line 56

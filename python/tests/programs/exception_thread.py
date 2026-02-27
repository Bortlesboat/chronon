"""Test program for multi-threaded stack traces with exception handling.

This program spawns 2 worker threads:
1. exception_worker: raises and catches an exception, then sleeps
2. normal_worker: performs busy work in a loop

Uses FIFO synchronization to signal readiness when both threads are active.
This tests that stack traces work correctly when exceptions are present.
"""

import sys
import threading
import time

threads_ready = threading.Barrier(3)


def exception_worker():
    try:
        raise ValueError("test exception")
    except ValueError:
        threads_ready.wait()
        while True:
            time.sleep(0.1)


def normal_worker():
    threads_ready.wait()
    while True:
        result = sum(range(1000))


def main():
    t1 = threading.Thread(target=exception_worker)
    t2 = threading.Thread(target=normal_worker)
    t1.start()
    t2.start()

    threads_ready.wait()

    fifo = sys.argv[1]
    with open(fifo, "w") as f:
        f.write("ready")

    t1.join()
    t2.join()


main()

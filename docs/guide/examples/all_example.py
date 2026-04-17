"""All mode example: a multi-threaded program with varied thread states.

All mode captures full thread metadata  -  GIL holder, CPU status, idle
state  -  giving a comprehensive picture of thread behavior.
"""

import hashlib
import threading
import time


def py_step(i):
    return ((i * 19) ^ (i >> 1)) % 2_000_003


def py_block(start, stop):
    subtotal = 0
    for i in range(start, stop):
        subtotal += py_step(i)
    return subtotal


def cpu_worker():
    """A thread doing pure Python CPU work (holds GIL)."""
    total = 0
    for start in range(0, 6_000_000, 300_000):
        total += py_block(start, start + 300_000)
    return total


def digest_round(payload):
    return hashlib.sha256(payload).hexdigest()


def native_worker():
    """A thread doing C extension work (releases GIL)."""
    for i in range(260):
        payload = f"native-{i}".encode() * 3500
        digest_round(payload)


def wait_io():
    time.sleep(0.35)


def io_worker():
    """A thread simulating I/O waits."""
    for _ in range(8):
        wait_io()


if __name__ == "__main__":
    threads = [
        threading.Thread(target=cpu_worker, name="cpu-thread"),
        threading.Thread(target=native_worker, name="native-thread"),
        threading.Thread(target=io_worker, name="io-thread"),
    ]
    for t in threads:
        t.start()

    # Main thread also does some work
    cpu_worker()

    for t in threads:
        t.join()

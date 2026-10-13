"""Holdout workloads for release benchmarks, separate from PGO training."""

import ctypes
import hashlib
import os
import sys
import threading
import time


def spin():
    print("ready", flush=True)
    value = 1
    while True:
        value = (value * 3 + 1) & 65535


def descend(depth):
    if depth:
        return descend(depth - 1)
    spin()


def main():
    kind, size = sys.argv[1], int(sys.argv[2])
    if len(sys.argv) > 3:
        os.sched_setaffinity(0, {int(sys.argv[3])})
    if sys.platform == "linux":
        # Yama allows the benchmark driver and its profiler children to attach
        # to this fixture. Do not change the host's ptrace policy.
        libc = ctypes.CDLL(None, use_errno=True)
        if libc.prctl(0x59616D61, os.getppid(), 0, 0, 0):
            raise OSError(ctypes.get_errno(), "PR_SET_PTRACER failed")

    if kind == "stack":
        descend(size)
    elif kind == "churn":
        functions = {}
        for index in range(size):
            exec(
                f"def work_{index}():\n    return sum(i * i for i in range({index + 150}))",
                functions,
            )
        work = [functions[f"work_{index}"] for index in range(size)]
        print("ready", flush=True)
        while True:
            for function in work:
                function()
    elif kind == "threads":

        def sleeper():
            while True:
                time.sleep(0.07)

        for _ in range(size):
            threading.Thread(target=sleeper, daemon=True).start()
        spin()
    elif kind == "native":
        print("ready", flush=True)
        while True:
            hashlib.pbkdf2_hmac("sha256", b"benchmark", b"release", 4096)
            sum(value * value for value in range(size * 100))
    else:
        raise ValueError(kind)


if __name__ == "__main__":
    main()

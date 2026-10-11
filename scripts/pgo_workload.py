"""Bounded Python and C workloads for release PGO training."""

import hashlib
import sys
import threading
import time


def python_work():
    return sum(value * value for value in range(500))


def native_work():
    # Spend time in C with the GIL released as well as in Python callbacks.
    hashlib.pbkdf2_hmac("sha256", b"chronon", b"pgo", 2000)
    sorted(range(100), key=lambda value: -value)


def descend(depth, work):
    if depth:
        return descend(depth - 1, work)
    return work()


def sleeper(stop_at):
    while time.monotonic() < stop_at:
        time.sleep(0.01)


def main():
    kind = sys.argv[1]
    stop_at = time.monotonic() + 30
    if kind == "threads":
        for _ in range(4):
            threading.Thread(target=sleeper, args=(stop_at,), daemon=True).start()

    work = native_work if kind in ("native", "threads") else python_work
    iteration = 0
    while time.monotonic() < stop_at:
        depth = 128 if kind == "deep" else (iteration % 32 if kind == "churn" else 4)
        descend(depth, work)
        iteration += 1


if __name__ == "__main__":
    main()

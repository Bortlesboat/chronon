"""Two workload phases for the profile query guide."""

import hashlib
import time


def arithmetic(seconds=3):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        sum(i * i for i in range(10_000))


def hash_values(seconds=3):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        for i in range(10_000):
            hashlib.sha256(str(i).encode()).digest()


if __name__ == "__main__":
    arithmetic()
    hash_values()

"""GIL mode example: C extension work vs pure Python work.

The GIL is released during hashlib's C computation, so GIL mode
reveals which code is actually holding the interpreter lock.
"""

import hashlib


def hash_work():
    """C extension work  -  releases the GIL during computation."""
    for _ in range(300):
        hashlib.sha256(b"data" * 250_000).hexdigest()


def python_work():
    """Pure Python  -  holds the GIL the entire time."""
    total = 0
    for i in range(5_000_000):
        total += i * i
    return total


def mixed_work():
    """A mix of Python and C work."""
    for _ in range(100):
        data = b"x" * 100_000
        hashlib.md5(data).hexdigest()
        sum(range(10_000))


if __name__ == "__main__":
    hash_work()
    python_work()
    mixed_work()

"""CPU mode example: heavy computation mixed with idle time.

CPU mode filters out the sleep, revealing only where CPU cycles are spent.
"""

import time


def matrix_multiply(size):
    """CPU-intensive nested loop simulating matrix work."""
    result = 0
    for i in range(size):
        for j in range(size):
            result += i * j
    return result


def wait_for_input():
    """Simulate waiting for external input."""
    time.sleep(2)


def compute_checksums(n):
    """Another CPU-bound function."""
    total = 0
    for i in range(n):
        total = (total + i * 31) & 0xFFFFFFFF
    return total


if __name__ == "__main__":
    wait_for_input()
    matrix_multiply(700)
    compute_checksums(5_000_000)
    wait_for_input()
    matrix_multiply(500)

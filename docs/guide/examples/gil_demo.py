"""Demonstrates the difference between CPU and GIL profiling modes.

matrix_multiply uses CPU but releases the GIL (BLAS calls).
python_aggregation uses CPU and holds the GIL (pure Python).

CPU mode shows both; GIL mode reveals only python_aggregation.
"""
import numpy as np
import time


def matrix_multiply():
    """NumPy linear algebra --- releases the GIL during BLAS calls."""
    a = np.random.randn(1500, 1500)
    for _ in range(5):
        a @ a


def python_aggregation():
    """Pure-Python loop --- holds the GIL the entire time."""
    total = 0.0
    for i in range(4_000_000):
        total += i * 0.001


if __name__ == "__main__":
    # Pre-warm numpy subsystems so profiling captures only real work
    _w = np.random.randn(2, 2)
    _w @ _w
    del _w
    time.sleep(1)

    matrix_multiply()
    python_aggregation()

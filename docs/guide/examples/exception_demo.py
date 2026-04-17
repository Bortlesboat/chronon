"""Demonstrates exception profiling mode.

safe_ratio raises and catches exceptions during array division.
build_features does normal feature engineering with no exceptions.

Exception mode captures only safe_ratio; wall mode captures both.
"""
import numpy as np
import time


def safe_ratio(a, b):
    """Compute a/b element-wise, catching division errors."""
    result = np.empty_like(a, dtype=float)
    for i in range(len(a)):
        try:
            if b[i] == 0:
                raise ZeroDivisionError
            result[i] = a[i] / b[i]
        except ZeroDivisionError:
            result[i] = np.nan
    return result


def build_features(n=800_000):
    """Normal feature engineering, no exceptions."""
    rng = np.random.default_rng(42)
    x = rng.standard_normal(n)
    return np.cumsum(x)


if __name__ == "__main__":
    # Pre-warm numpy subsystems so profiling captures only real work
    np.random.default_rng(0).standard_normal(1)
    np.cumsum(np.ones(2))
    time.sleep(2)

    rng = np.random.default_rng(0)
    for _ in range(5000):
        a = rng.standard_normal(10_000)
        b = rng.choice([0.0, 1.0, 2.0], 10_000, p=[0.3, 0.4, 0.3])
        safe_ratio(a, b)
    build_features(n=10_000_000)

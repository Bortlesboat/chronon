"""Wall vs CPU mode demo."""
import numpy as np
import time


def fetch_data():
    """Simulate waiting for data from a remote source."""
    time.sleep(2)
    return np.random.default_rng(0).standard_normal(2_000_000)


def transform(data):
    """CPU-bound work: sort, cumsum, FFT."""
    data = np.sort(data)
    data = np.cumsum(data)
    np.fft.rfft(data)
    return data


if __name__ == "__main__":
    # Pre-warm numpy subsystems so profiling captures only real work
    np.random.default_rng(0).standard_normal(1)
    np.fft.rfft(np.ones(8))
    np.sort(np.ones(2))
    time.sleep(1)

    data = fetch_data()
    transform(data)

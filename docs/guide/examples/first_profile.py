"""Getting started: signal processing pipeline."""
import numpy as np
import time


def generate_signal(n=10_000_000):
    """Create a noisy composite signal."""
    rng = np.random.default_rng(42)
    t = np.linspace(0, 100, n)
    return np.sin(2 * np.pi * t) + rng.standard_normal(n) * 0.5


def smooth(signal, window=500):
    """Moving-average filter via convolution."""
    kernel = np.ones(window) / window
    return np.convolve(signal, kernel, mode="same")


def compute_spectrum(signal):
    """FFT power spectrum."""
    fft = np.fft.rfft(signal)
    return np.abs(fft) ** 2


def run_analysis():
    signal = generate_signal()
    cleaned = smooth(signal)
    spectrum = compute_spectrum(cleaned)
    return spectrum


if __name__ == "__main__":
    # Pre-warm numpy subsystems so profiling captures only real work
    np.random.default_rng(0).standard_normal(1)
    np.fft.rfft(np.ones(8))
    np.convolve(np.ones(4), np.ones(2))
    np.linspace(0, 1, 2)
    time.sleep(1)

    for _ in range(3):
        run_analysis()

"""Subprocess tracking demo with multiprocessing."""
from multiprocessing import Process
import numpy as np
import time


def process_chunk(chunk_id):
    """Each worker does matrix math on its chunk."""
    rng = np.random.default_rng(chunk_id)
    for _ in range(20):
        data = rng.standard_normal((500_000, 10))
        # Normalize
        data = (data - data.mean(axis=0)) / data.std(axis=0)
        # Covariance + eigendecomposition
        cov = data.T @ data / len(data)
        np.linalg.eigh(cov)


if __name__ == "__main__":
    # Pre-warm numpy subsystems so profiling captures only real work
    _w = np.random.default_rng(0).standard_normal((2, 2))
    np.linalg.eigh(_w.T @ _w)
    del _w
    time.sleep(1)

    procs = [Process(target=process_chunk, args=(i,)) for i in range(4)]
    for p in procs:
        p.start()
    for p in procs:
        p.join()

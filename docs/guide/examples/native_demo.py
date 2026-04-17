"""Portfolio risk  -  drives deep into BLAS/LAPACK C code."""
import numpy as np
import time


def simulate_returns(n_assets=1500, n_days=2000):
    """Generate random daily returns."""
    rng = np.random.default_rng(42)
    return rng.standard_normal((n_days, n_assets)) * 0.02


def compute_risk(returns):
    """Covariance + SVD  -  hits BLAS dgemm and LAPACK dgesdd."""
    cov = returns.T @ returns / len(returns)
    U, s, Vt = np.linalg.svd(cov)
    return s


if __name__ == "__main__":
    # Pre-warm numpy subsystems so profiling captures only real work
    _w = np.random.default_rng(0).standard_normal((2, 2))
    np.linalg.svd(_w)
    _w.T @ _w
    del _w
    time.sleep(1)

    returns = simulate_returns()
    for _ in range(5):
        compute_risk(returns)

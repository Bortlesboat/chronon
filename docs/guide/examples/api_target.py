# api_target.py - Target script for the Python API tutorial
import time
import hashlib

def compute_hashes(n=500_000):
    """CPU-bound: compute SHA-256 hashes."""
    for i in range(n):
        hashlib.sha256(str(i).encode()).hexdigest()

def wait_for_io():
    """Simulate I/O wait."""
    time.sleep(1)

def run():
    wait_for_io()
    compute_hashes()
    wait_for_io()

if __name__ == "__main__":
    run()

#!/usr/bin/env python3
"""Target program for checking Chronon multi-thread sampling rate."""

from __future__ import annotations

import argparse
import os
import threading
import time


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument("--threads", type=int, default=10)
    parser.add_argument("--seconds", type=float, default=30.0)
    return parser.parse_args()


def sleep_loop(index: int, ready: threading.Barrier, stop_at: float) -> None:
    native_id = threading.get_native_id()
    print(f"worker {index:02d} native_tid={native_id}", flush=True)
    ready.wait()
    while time.monotonic() < stop_at:
        time.sleep(0.1)


# Keep distinct function names so collapsed-stack output shows one line per
# worker instead of merging all worker samples into a single stack count.
def worker_00(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(0, ready, stop_at)


def worker_01(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(1, ready, stop_at)


def worker_02(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(2, ready, stop_at)


def worker_03(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(3, ready, stop_at)


def worker_04(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(4, ready, stop_at)


def worker_05(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(5, ready, stop_at)


def worker_06(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(6, ready, stop_at)


def worker_07(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(7, ready, stop_at)


def worker_08(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(8, ready, stop_at)


def worker_09(ready: threading.Barrier, stop_at: float) -> None:
    sleep_loop(9, ready, stop_at)


WORKERS = [
    worker_00,
    worker_01,
    worker_02,
    worker_03,
    worker_04,
    worker_05,
    worker_06,
    worker_07,
    worker_08,
    worker_09,
]


def main() -> None:
    args = parse_args()
    if not 1 <= args.threads <= len(WORKERS):
        raise SystemExit(f"--threads must be between 1 and {len(WORKERS)}")

    stop_at = time.monotonic() + args.seconds
    ready = threading.Barrier(args.threads + 1)
    threads = [
        threading.Thread(
            target=WORKERS[idx], args=(ready, stop_at), name=f"worker-{idx:02d}"
        )
        for idx in range(args.threads)
    ]

    for thread in threads:
        thread.start()

    ready.wait()
    print(f"ready pid={os.getpid()} threads={args.threads}", flush=True)

    for thread in threads:
        thread.join()


if __name__ == "__main__":
    main()

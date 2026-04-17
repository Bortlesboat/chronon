"""Wall-clock mode example: a program that mixes CPU work with waiting."""

import time


def fetch_data():
    """Simulate a network call that blocks for a while."""
    time.sleep(1.5)


def parse_records(n):
    """Pure Python parsing work."""
    total = 0
    for i in range(n):
        total += i * i
    return total


def transform(records):
    """Transform step that does moderate CPU work."""
    return sum(x % 7 for x in range(records))


def run_pipeline():
    fetch_data()
    records = parse_records(3_000_000)
    transform(records)


if __name__ == "__main__":
    for _ in range(3):
        run_pipeline()

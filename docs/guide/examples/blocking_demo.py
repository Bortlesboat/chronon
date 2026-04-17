"""Demonstrates when blocking mode matters.

Rapid generator switching creates torn stacks in non-blocking mode.
"""


def gen_a():
    value = 1
    while True:
        value = (value * 3 + 1) % 997
        yield value


def gen_b():
    value = 2
    while True:
        value = (value * 5 + 7) % 991
        yield value


def pull_pair(a, b):
    return next(a) + next(b)


def merge_pair(value):
    return (value * 11 + 17) % 10_003

def interleave():
    a, b = gen_a(), gen_b()
    total = 0
    for _ in range(9_000_000):
        total += merge_pair(pull_pair(a, b))
    return total

if __name__ == "__main__":
    interleave()

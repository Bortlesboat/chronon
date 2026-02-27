"""Test program for blocking mode stack accuracy testing.

This program uses a generator consumed in a loop to test that blocking mode
correctly captures stack traces. When consume_generator is on the arithmetic
lines (temp1, temp2, etc.), fibonacci_generator should NOT be in the stack at all.

This tests that we don't get torn/inconsistent stack reads where a generator
appears to be active when it's actually suspended.
"""

import sys


def fibonacci_generator(n):
    a, b = 0, 1
    for _ in range(n):
        yield a
        a, b = b, a + b


def consume_generator():
    gen = fibonacci_generator(10000)
    for value in gen:
        temp1 = value + 1
        temp2 = value * 2
        temp3 = value - 1
        result = temp1 + temp2 + temp3


def main():
    fifo = sys.argv[1]
    with open(fifo, "w") as f:
        f.write("ready")
    while True:
        consume_generator()


main()

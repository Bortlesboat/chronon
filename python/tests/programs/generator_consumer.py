"""Test program for blocking mode stack accuracy testing.

This program uses a generator consumed in a loop to test that blocking mode
correctly captures stack traces. When consume_generator is on the arithmetic
lines (temp1, temp2, etc.), fibonacci_generator should NOT be in the stack at all.

This tests that we don't get torn/inconsistent stack reads where a generator
appears to be active when it's actually suspended.

Line numbers for verification:
- fibonacci_generator: line 16
- yield in fibonacci_generator: line 19
- consume_generator: line 23
- for value in gen: line 25
- temp1 = value + 1: line 26
- temp2 = value * 2: line 27
- temp3 = value - 1: line 28
- result = ...: line 29
- main: line 32
- fifo write: line 34
- infinite loop: line 36
"""
import sys


def fibonacci_generator(n):  # line 16
    a, b = 0, 1
    for _ in range(n):
        yield a  # line 19
        a, b = b, a + b


def consume_generator():  # line 23
    gen = fibonacci_generator(10000)
    for value in gen:  # line 25
        temp1 = value + 1  # line 26
        temp2 = value * 2  # line 27
        temp3 = value - 1  # line 28
        result = temp1 + temp2 + temp3  # line 29


def main():  # line 32
    fifo = sys.argv[1]
    with open(fifo, "w") as f:  # line 34
        f.write("ready")
    while True:  # line 36
        consume_generator()


main()  # line 40

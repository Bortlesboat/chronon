"""Run Python work in a subinterpreter. Requires CPython 3.14 or newer."""

from concurrent import interpreters


def calculate():
    import time

    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        sum(i * i for i in range(10_000))


if __name__ == "__main__":
    interpreter = interpreters.create()
    try:
        print("Ready", flush=True)
        interpreter.call(calculate)
    finally:
        interpreter.close()

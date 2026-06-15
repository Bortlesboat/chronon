import functools
import threading
import time


def deep_sleep():
    time.sleep(1000)


def inner_callback():
    deep_sleep()


def middle_callback():
    inner_callback()


def sorted_key_callback(x):
    middle_callback()
    return x


def reduce_callback(acc, x):
    sorted_key_callback(x)
    return acc


def with_reduce():
    functools.reduce(reduce_callback, range(1), 0)


def with_partial():
    fn = functools.partial(with_reduce)
    fn()


def outer_func():
    with_partial()


def worker_thread():
    outer_func()


threads = [threading.Thread(target=worker_thread, daemon=True) for _ in range(4)]
for t in threads:
    t.start()
time.sleep(0.5)
print("ready", flush=True)
time.sleep(1000)

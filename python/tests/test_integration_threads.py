"""Integration tests for chronon profiler.

Uses socket-based synchronization for deterministic sampling.
"""

import os
import sys
import time
from pathlib import Path

import pytest

from chronon import Profiler, SamplingMode, is_python_process, read_profile

from .helpers import (
    SHORT_TIMEOUT,
    ScriptFactory,
    ServerSocketFixture,
    managed_subprocess,
    spawn_test_subprocess,
    _wait_for_signal,
    _wait_for_signals,
    retry_sample,
    find_thread_with_function,
    find_thread_with_frame,
    find_frame,
    get_function_names,
    count_threads_at,
    assert_frame_matches,
    profile_process_blocking,
)

class TestMultipleThreads:
    """Tests for multi-threaded scenarios."""

    def test_multiple_threads_stack_traces(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
        """Test that we get correct stack traces for multiple threads."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket, threading

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            threads_ready = threading.Barrier(4)

            def thread_func_1():              # line 9
                thread_func_2()               # line 10

            def thread_func_2():              # line 12
                thread_func_3()               # line 13

            def thread_func_3():              # line 15
                threads_ready.wait()
                time.sleep(10_000)            # line 17

            def main_func():                  # line 20
                threads = [threading.Thread(target=thread_func_1) for _ in range(3)]
                for t in threads:
                    t.start()
                threads_ready.wait()
                sock.sendall(b'ready\\n')
                for t in threads:
                    t.join()

            main_func()                       # line 30
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)

                # Retry until all 3 workers reach time.sleep (line 17).
                sample = retry_sample(
                    profiler,
                    lambda s: count_threads_at(s, "thread_func_3", 17) == 3,
                )

                # THEN

                worker_threads = [
                    t
                    for t in sample
                    if find_frame(t, lambda f: f.function == "thread_func_3")
                    is not None
                ]

                assert len(worker_threads) == 3, (
                    f"Expected 3 worker threads, found {len(worker_threads)}"
                )

                for thread in worker_threads:
                    func_names = get_function_names(thread)
                    our_funcs = [f for f in func_names if f.startswith("thread_func")]
                    assert our_funcs == [
                        "thread_func_3",
                        "thread_func_2",
                        "thread_func_1",
                    ]

                    func3_frame = find_frame(
                        thread, lambda f: f.function == "thread_func_3"
                    )
                    func2_frame = find_frame(
                        thread, lambda f: f.function == "thread_func_2"
                    )
                    func1_frame = find_frame(
                        thread, lambda f: f.function == "thread_func_1"
                    )
                    assert func3_frame is not None
                    assert func2_frame is not None
                    assert func1_frame is not None

                    assert_frame_matches(
                        func3_frame, funcname="thread_func_3", lineno=17
                    )
                    assert_frame_matches(
                        func2_frame, funcname="thread_func_2", lineno=13
                    )
                    assert_frame_matches(
                        func1_frame, funcname="thread_func_1", lineno=10
                    )

            finally:
                client.close()

    def test_thread_ids_unique(
        self, server_socket: ServerSocketFixture, temp_script: ScriptFactory
    ) -> None:
        """Test that thread IDs are unique."""
        # GIVEN

        sock, port = server_socket
        script = temp_script(f"""
            import time, socket, threading

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(('localhost', {port}))

            threads_ready = threading.Barrier(4)

            def worker():
                threads_ready.wait()
                time.sleep(10_000)

            threads = [threading.Thread(target=worker) for _ in range(3)]
            for t in threads:
                t.start()

            threads_ready.wait()
            sock.sendall(b'ready\\n')
            for t in threads:
                t.join()
        """)

        # WHEN

        with managed_subprocess([sys.executable, str(script)]) as proc:
            client, _ = sock.accept()
            try:
                _wait_for_signal(client, b"ready")

                profiler = Profiler(proc.pid)
                sample = retry_sample(profiler, lambda s: len(s) >= 4)

                thread_ids = [t.id for t in sample]

                # THEN

                assert len(thread_ids) == len(set(thread_ids)), (
                    f"Duplicate thread IDs found: {thread_ids}"
                )

            finally:
                client.close()

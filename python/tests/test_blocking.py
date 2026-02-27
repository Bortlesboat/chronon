"""Tests for blocking mode sampling profiler.

When using blocking mode, the target process is stopped during sampling.
This ensures that we see accurate stack traces where functions appear
in the correct caller/callee relationship.
"""

import textwrap
from pathlib import Path

import pytest

from chronon import read_profile

from .helpers import assert_frame_matches, profile_process_blocking, spawn_test_subprocess


PROFILING_DURATION_SEC = 1.0


class TestBlockingModeStackAccuracy:
    """Test that blocking mode produces accurate stack traces."""

    GENERATOR_SCRIPT = textwrap.dedent("""
        def fibonacci_generator(n):       # line 2
            a, b = 0, 1                    # line 3
            for _ in range(n):             # line 4
                yield a                    # line 5
                a, b = b, a + b            # line 6

        def consume_generator():           # line 8
            gen = fibonacci_generator(10000)  # line 9
            for value in gen:              # line 10
                temp1 = value + 1          # line 11
                temp2 = value * 2          # line 12
                temp3 = value - 1          # line 13
                result = temp1 + temp2 + temp3  # line 14

        def main():                        # line 16
            while True:                    # line 17
                consume_generator()        # line 18

        _test_sock.sendall(b"working")
        main()
    """).lstrip("\n")

    # Line numbers where fibonacci_generator should NOT be in the stack
    # Socket injection adds 5 lines offset
    ARITHMETIC_LINES = {15, 16, 17, 18}

    def test_generator_not_under_consumer_arithmetic(self, tmp_path: Path) -> None:
        """Test that fibonacci_generator doesn't appear when consume_generator does arithmetic."""
        # GIVEN

        output_path = tmp_path / "profile.bin"

        # WHEN

        with spawn_test_subprocess(
            self.GENERATOR_SCRIPT, wait_for_working=True
        ) as subproc:
            profile_process_blocking(
                subproc.process.pid,
                str(output_path),
                duration_secs=PROFILING_DURATION_SEC,
                sample_interval_us=100,
                blocking=True,
            )

        profile = read_profile(str(output_path))
        stacks = profile._heatmap_data("<string>").collapsed_stacks

        total_samples = 0
        invalid_stacks = 0
        arithmetic_samples = 0

        for row in stacks:
            stack_str = row.stack
            count = row.count
            total_samples += count

            if not stack_str:
                continue

            frames = []
            for frame_str in stack_str.split(";"):
                if "(" in frame_str and ")" in frame_str:
                    func_name = frame_str.split(" (")[0].strip()
                    loc_part = frame_str.split("(")[1].rstrip(")")
                    if ":" in loc_part:
                        parts = loc_part.rsplit(":", 1)
                        try:
                            lineno = int(parts[1])
                            frames.append((func_name, lineno))
                        except ValueError:
                            frames.append((func_name, -1))
                    else:
                        frames.append((func_name, -1))
                else:
                    frames.append((frame_str.strip(), -1))

            for func_name, lineno in frames:
                if func_name == "consume_generator" and lineno in self.ARITHMETIC_LINES:
                    arithmetic_samples += count
                    func_names = [f[0] for f in frames]
                    if "fibonacci_generator" in func_names:
                        invalid_stacks += count
                    break

        # THEN

        assert total_samples > 10
        assert arithmetic_samples > 0
        assert invalid_stacks == 0

    def test_blocking_captures_consistent_call_chain(self, tmp_path: Path) -> None:
        """Test that blocking mode captures consistent call chains."""
        # GIVEN

        script = textwrap.dedent("""
            def level_4():                 # line 2
                x = 0                      # line 3
                while True:                # line 4
                    x += 1                 # line 5

            def level_3():                 # line 7
                level_4()                  # line 8

            def level_2():                 # line 10
                level_3()                  # line 11

            def level_1():                 # line 13
                level_2()                  # line 14

            _test_sock.sendall(b"working")
            level_1()
        """).lstrip("\n")

        output_path = tmp_path / "profile.bin"

        # WHEN

        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            profile_process_blocking(
                subproc.process.pid,
                str(output_path),
                duration_secs=0.5,
                sample_interval_us=100,
                blocking=True,
            )

        profile = read_profile(str(output_path))
        stacks = profile._heatmap_data("<string>").collapsed_stacks

        stacks_with_levels = 0

        for row in stacks:
            stack_str = row.stack
            frames = []
            for frame_str in stack_str.split(";"):
                if "(" in frame_str:
                    func_name = frame_str.split(" (")[0].strip()
                    frames.append(func_name)
                else:
                    frames.append(frame_str.strip())

            level_funcs = [f for f in frames if f.startswith("level_")]

            if len(level_funcs) >= 2:
                stacks_with_levels += 1
                expected_order = ["level_1", "level_2", "level_3", "level_4"]
                present_order = [f for f in expected_order if f in level_funcs]
                level_indices = [level_funcs.index(f) for f in present_order]

                # THEN

                assert level_indices == sorted(level_indices)

        assert stacks_with_levels > 0

    def test_blocking_vs_nonblocking_accuracy(self, tmp_path: Path) -> None:
        """Compare blocking vs non-blocking mode for stack consistency."""
        # GIVEN

        script = textwrap.dedent("""
            import time

            def inner():                   # line 4
                x = 0                      # line 5
                while True:                # line 6
                    x += 1                 # line 7

            def outer():                   # line 9
                inner()                    # line 10

            _test_sock.sendall(b"working")
            outer()
        """).lstrip("\n")

        blocking_path = tmp_path / "blocking.bin"
        nonblocking_path = tmp_path / "nonblocking.bin"

        # WHEN

        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            profile_process_blocking(
                subproc.process.pid,
                str(blocking_path),
                duration_secs=0.5,
                sample_interval_us=100,
                blocking=True,
            )

        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            profile_process_blocking(
                subproc.process.pid,
                str(nonblocking_path),
                duration_secs=0.5,
                sample_interval_us=100,
                blocking=False,
            )

        blocking_profile = read_profile(str(blocking_path))
        nonblocking_profile = read_profile(str(nonblocking_path))

        # THEN

        assert blocking_profile.sample_count > 0
        assert nonblocking_profile.sample_count > 0

        blocking_stacks_checked = 0
        for row in blocking_profile._heatmap_data("<string>").collapsed_stacks:
            stack_str = row.stack
            frames = []
            for frame_str in stack_str.split(";"):
                if "(" in frame_str:
                    func_name = frame_str.split(" (")[0].strip()
                    frames.append(func_name)

            if "inner" in frames and "outer" in frames:
                blocking_stacks_checked += 1
                inner_idx = frames.index("inner")
                outer_idx = frames.index("outer")
                assert outer_idx < inner_idx

        assert blocking_stacks_checked > 0


class TestBlockingModeLineAccuracy:
    """Test that blocking mode captures accurate line numbers."""

    def test_line_numbers_in_loop(self, tmp_path: Path) -> None:
        """Test that line numbers are accurately captured in tight loops."""
        # GIVEN

        script = textwrap.dedent("""
            def work():                    # line 2
                total = 0                  # line 3
                while True:                # line 4
                    for i in range(100):   # line 5
                        total += i         # line 6
                        total -= i // 2    # line 7
                        total += 1         # line 8

            _test_sock.sendall(b"working")
            work()
        """).lstrip("\n")

        output_path = tmp_path / "profile.bin"

        # WHEN

        with spawn_test_subprocess(script, wait_for_working=True) as subproc:
            profile_process_blocking(
                subproc.process.pid,
                str(output_path),
                duration_secs=0.5,
                sample_interval_us=100,
                blocking=True,
            )

        profile = read_profile(str(output_path))
        line_times = profile._heatmap_data("<string>").cumulative_line_times

        work_lines = {}
        for line, time_us in line_times.items():
            if 8 <= line <= 12:
                work_lines[line] = time_us

        # THEN

        assert len(work_lines) >= 2

        for line, time_us in work_lines.items():
            assert time_us > 0

"""Pytest configuration - fixtures are loaded from here automatically."""

# Re-export fixtures from helpers so pytest can find them
from .helpers import (
    server_socket,
    temp_script,
    fifo_script,
)

# Re-export helper functions for use in tests
from .helpers import (
    find_thread_with_function,
    find_thread_with_frame,
    find_frame,
    get_function_names,
    get_thread_by_id,
    get_thread_statuses,
    assert_frame_matches,
    assert_function_order,
    retry_sample,
)

__all__ = [
    "server_socket",
    "temp_script",
    "fifo_script",
    "find_thread_with_function",
    "find_thread_with_frame",
    "find_frame",
    "get_function_names",
    "get_thread_by_id",
    "get_thread_statuses",
    "assert_frame_matches",
    "assert_function_order",
    "retry_sample",
]

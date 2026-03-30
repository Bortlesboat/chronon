"""Tests for Jupyter integration helpers."""

from __future__ import annotations

from typing import Any, cast
from types import SimpleNamespace

import pytest

from chronon import jupyter


def _profile_magic() -> Any:
    if not jupyter.HAS_IPYTHON:
        pytest.skip("IPython is not available in this environment")
    return cast(Any, jupyter.ProfileMagic)(shell=SimpleNamespace(user_ns={}))


class _FakeJob:
    def __init__(self, done: bool = False, wait_result: object | None = None) -> None:
        self.done = done
        self.cancel_calls = 0
        self.wait_calls = 0
        self.last_wait_timeout: float | None = None
        self.wait_result = wait_result

    def cancel(self) -> None:
        self.cancel_calls += 1
        self.done = True

    def wait(self, timeout: float) -> object | None:
        self.wait_calls += 1
        self.last_wait_timeout = timeout
        return self.wait_result


def test_sampling_mode_maps_known_values_and_fallback() -> None:
    magic = _profile_magic()

    assert magic._sampling_mode("wall") == jupyter.SamplingMode.All
    assert magic._sampling_mode("cpu") == jupyter.SamplingMode.CpuOnly
    assert magic._sampling_mode("gil") == jupyter.SamplingMode.GilOnly
    assert magic._sampling_mode("exception") == jupyter.SamplingMode.Exception
    assert magic._sampling_mode("unknown") == jupyter.SamplingMode.All


def test_start_profile_job_uses_unbounded_default_duration(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    magic = _profile_magic()
    captured: dict[str, Any] = {}

    def _fake_profile_process(**kwargs: object) -> object:
        captured.update(kwargs)
        return object()

    monkeypatch.setattr(jupyter, "profile_process", _fake_profile_process)

    magic._start_profile_job(
        SimpleNamespace(
            duration=None,
            interval=100,
            mode="wall",
            native=False,
            blocking=False,
            opcodes=False,
        ),
        "tmp.chronon",
    )

    assert captured["pid"] > 0
    assert captured["output_path"] == "tmp.chronon"
    assert captured["duration_secs"] == magic._DEFAULT_DURATION_SECS


def test_start_profile_job_respects_explicit_duration(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    magic = _profile_magic()
    captured: dict[str, Any] = {}

    def _fake_profile_process(**kwargs: object) -> object:
        captured.update(kwargs)
        return object()

    monkeypatch.setattr(jupyter, "profile_process", _fake_profile_process)

    magic._start_profile_job(
        SimpleNamespace(
            duration=0.05,
            interval=100,
            mode="wall",
            native=False,
            blocking=False,
            opcodes=False,
        ),
        "tmp.chronon",
    )

    assert captured["duration_secs"] == magic._MIN_DURATION_SECS


def test_profile_duration_secs_defaults_and_clamps() -> None:
    magic = _profile_magic()

    assert (
        magic._profile_duration_secs(SimpleNamespace(duration=None))
        == magic._DEFAULT_DURATION_SECS
    )
    assert (
        magic._profile_duration_secs(SimpleNamespace(duration=0.05))
        == magic._MIN_DURATION_SECS
    )
    assert magic._profile_duration_secs(SimpleNamespace(duration=1.5)) == 1.5


def test_stop_job_cancels_active_job() -> None:
    magic = _profile_magic()
    job = _FakeJob(done=False)

    magic._stop_job(job)

    assert job.cancel_calls == 1
    assert job.wait_calls == 1


def test_stop_job_ignores_completed_job() -> None:
    magic = _profile_magic()
    job = _FakeJob(done=True)

    magic._stop_job(job)

    assert job.cancel_calls == 0
    assert job.wait_calls == 0


def test_render_profile_safe_reports_oserror(
    capsys: pytest.CaptureFixture[str],
) -> None:
    magic = _profile_magic()

    def _fail(*_args: object, **_kwargs: object) -> None:
        raise OSError("render failed")

    magic._render_profile = _fail  # type: ignore[attr-defined]
    magic._render_profile_safe("cell()", "cell.py", "tmp.chronon", "out.chronon")

    output = capsys.readouterr().out
    assert (
        output
        == "Chronon collected samples but failed to render profile: render failed\n"
        "Raw profile kept at: out.chronon\n"
    )


def test_finish_profile_job_cancels_running_job_before_wait() -> None:
    magic = _profile_magic()
    result = object()
    job = _FakeJob(done=False, wait_result=result)

    finished = magic._finish_profile_job(job, SimpleNamespace(duration=30.0))

    assert finished is result
    assert job.cancel_calls == 1
    assert job.wait_calls == 1
    assert job.last_wait_timeout == 35.0


def test_finish_profile_job_skips_cancel_for_completed_job() -> None:
    magic = _profile_magic()
    result = object()
    job = _FakeJob(done=True, wait_result=result)

    finished = magic._finish_profile_job(job, SimpleNamespace(duration=1.5))

    assert finished is result
    assert job.cancel_calls == 0
    assert job.wait_calls == 1
    assert job.last_wait_timeout == 6.5


def test_finish_profile_job_uses_default_timeout_for_omitted_duration() -> None:
    magic = _profile_magic()
    result = object()
    job = _FakeJob(done=True, wait_result=result)

    finished = magic._finish_profile_job(job, SimpleNamespace(duration=None))

    assert finished is result
    assert job.last_wait_timeout == magic._DEFAULT_DURATION_SECS + 5

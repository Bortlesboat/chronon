"""Tests for Jupyter integration helpers."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from chronon import jupyter


def _profile_magic() -> object:
    if not jupyter.HAS_IPYTHON:
        pytest.skip("IPython is not available in this environment")
    return jupyter.ProfileMagic(shell=SimpleNamespace(user_ns={}))


class _FakeJob:
    def __init__(self, done: bool = False) -> None:
        self.done = done
        self.cancel_calls = 0
        self.wait_calls = 0

    def cancel(self) -> None:
        self.cancel_calls += 1

    def wait(self, timeout: float) -> None:
        self.wait_calls += 1


def test_sampling_mode_maps_known_values_and_fallback() -> None:
    magic = _profile_magic()

    assert magic._sampling_mode("wall") == jupyter.SamplingMode.All
    assert magic._sampling_mode("cpu") == jupyter.SamplingMode.CpuOnly
    assert magic._sampling_mode("gil") == jupyter.SamplingMode.GilOnly
    assert magic._sampling_mode("exception") == jupyter.SamplingMode.Exception
    assert magic._sampling_mode("unknown") == jupyter.SamplingMode.All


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


def test_render_profile_safe_reports_oserror(capsys: pytest.CaptureFixture[str]) -> None:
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

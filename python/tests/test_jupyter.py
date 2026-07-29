"""Tests for Jupyter integration helpers."""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any, cast

import pytest

from chronon import jupyter


def _profile_magic() -> Any:
    if not jupyter.HAS_IPYTHON:
        pytest.skip("IPython is not available in this environment")
    return cast(Any, jupyter.ProfileMagic)(shell=SimpleNamespace(user_ns={}))


def test_sampling_mode_maps_known_values_and_fallback() -> None:
    magic = _profile_magic()

    assert magic._sampling_mode("wall") == jupyter.SamplingMode.All
    assert magic._sampling_mode("cpu") == jupyter.SamplingMode.CpuOnly
    assert magic._sampling_mode("gil") == jupyter.SamplingMode.GilOnly
    assert magic._sampling_mode("exception") == jupyter.SamplingMode.Exception
    assert magic._sampling_mode("unknown") == jupyter.SamplingMode.All


def test_profile_context_uses_unbounded_default_duration(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    magic = _profile_magic()
    captured: dict[str, Any] = {}

    def _fake_profile_self(**kwargs: object) -> object:
        captured.update(kwargs)
        return object()

    monkeypatch.setattr(jupyter, "profile_self", _fake_profile_self)

    magic._profile_context(
        SimpleNamespace(
            duration=None,
            interval=100,
            mode="wall",
            opcodes=False,
        ),
        "tmp.chronon",
    )

    assert captured == {
        "output": "tmp.chronon",
        "duration_secs": None,
        "interval_us": 100,
        "mode": jupyter.SamplingMode.All,
        "opcodes": False,
    }


def test_profile_context_respects_explicit_duration(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    magic = _profile_magic()
    captured: dict[str, Any] = {}

    def _fake_profile_self(**kwargs: object) -> object:
        captured.update(kwargs)
        return object()

    monkeypatch.setattr(jupyter, "profile_self", _fake_profile_self)

    magic._profile_context(
        SimpleNamespace(
            duration=0.05,
            interval=100,
            mode="wall",
            opcodes=False,
        ),
        "tmp.chronon",
    )

    assert captured["duration_secs"] == magic._MIN_DURATION_SECS


def test_profile_duration_secs_defaults_and_clamps() -> None:
    magic = _profile_magic()

    assert magic._profile_duration_secs(SimpleNamespace(duration=None)) is None
    assert (
        magic._profile_duration_secs(SimpleNamespace(duration=0.05))
        == magic._MIN_DURATION_SECS
    )
    assert magic._profile_duration_secs(SimpleNamespace(duration=1.5)) == 1.5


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

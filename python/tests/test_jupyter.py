"""Tests for Jupyter integration helpers."""

from __future__ import annotations

import html
import json
from types import SimpleNamespace
from typing import Any, cast

import pytest

from chronon import jupyter, visualization


def test_heatmap_html_preserves_opcode_data_and_unicode_highlights(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    data = SimpleNamespace(
        cumulative_line_times={1: 2},
        self_line_times={1: 2},
        opcode_stats=[
            SimpleNamespace(
                line=1,
                opcode=44,
                count=2,
                positions=[SimpleNamespace(column=1, end_column=4, count=2)],
            )
        ],
        runtime_stats=SimpleNamespace(
            total_samples=2, gil_held=1, gil_requested=0, has_exception=0, gc_samples=0
        ),
        collapsed_stacks=[],
    )
    profile = SimpleNamespace(
        sample_count=2,
        sample_interval_us=100,
        python_version=(3, 14, 0),
        has_opcodes=lambda: True,
        _heatmap_data=lambda *_args, **_kwargs: data,
    )
    monkeypatch.setattr(
        visualization,
        "_get_opcode_mapping",
        lambda: {"names": {44: "test"}, "deopt": {44: 1}},
    )

    rendered = visualization.render_heatmap_html(
        'é<&"😀', cast(Any, profile), "test.py"
    )

    opcode_json = json.dumps({"44": {"count": 2, "positions": {"1,4": 2}}})
    highlight = 'é<span class="code-highlight specialized">&lt;&amp;&quot;</span>😀'
    assert f'data-opcodes="{html.escape(opcode_json, quote=True)}"' in rendered
    assert f'data-spec-code="{html.escape(highlight, quote=True)}"' in rendered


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
            subinterpreters=False,
        ),
        "tmp.chronon",
    )

    assert captured == {
        "output": "tmp.chronon",
        "duration_secs": None,
        "interval_us": 100,
        "mode": jupyter.SamplingMode.All,
        "opcodes": False,
        "subinterpreters": False,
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
            subinterpreters=False,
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

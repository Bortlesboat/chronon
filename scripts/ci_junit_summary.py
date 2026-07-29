#!/usr/bin/env python3

"""Render a JUnit report in the GitHub Actions job summary."""

from __future__ import annotations

import os
import sys
import xml.etree.ElementTree as ET
from pathlib import Path


def workflow_command_escape(value: str) -> str:
    return value.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def markdown_escape(value: str) -> str:
    return value.replace("\\", "\\\\").replace("|", "\\|").replace("`", "\\`")


def append_summary(lines: list[str]) -> None:
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if not summary_path:
        return
    with Path(summary_path).open("a", encoding="utf-8") as summary:
        summary.write("\n".join(lines))
        summary.write("\n")


def report_problem(label: str, message: str, test_outcome: str) -> int:
    append_summary(
        [f"## {markdown_escape(label)}", "", f"⚠️ {markdown_escape(message)}"]
    )
    print(
        f"::warning title=JUnit report unavailable::{workflow_command_escape(message)}",
        file=sys.stderr,
    )
    return 1 if test_outcome == "success" else 0


def main() -> int:
    if len(sys.argv) not in (2, 3):
        print(f"usage: {sys.argv[0]} <junit.xml> [label]", file=sys.stderr)
        return 2

    report_path = Path(sys.argv[1])
    label = sys.argv[2] if len(sys.argv) == 3 else report_path.stem
    test_outcome = os.environ.get("TEST_OUTCOME", "unknown")

    if not report_path.is_file():
        return report_problem(
            label, f"JUnit report not found: {report_path}", test_outcome
        )

    try:
        root = ET.parse(report_path).getroot()
    except (ET.ParseError, OSError) as error:
        return report_problem(
            label, f"Could not parse {report_path}: {error}", test_outcome
        )

    cases = root.findall(".//testcase")
    failures = [case for case in cases if case.find("failure") is not None]
    errors = [case for case in cases if case.find("error") is not None]
    skipped = [case for case in cases if case.find("skipped") is not None]
    passed = len(cases) - len(failures) - len(errors) - len(skipped)
    duration = root.get("time")
    if duration is None:
        suite_times = [
            float(suite.get("time", "0") or 0) for suite in root.findall("./testsuite")
        ]
        duration = f"{sum(suite_times):.3f}" if suite_times else "unknown"

    lines = [
        f"## {markdown_escape(label)}",
        "",
        "| Tests | Passed | Failed | Errors | Skipped | Time |",
        "| ---: | ---: | ---: | ---: | ---: | ---: |",
        (
            f"| {len(cases)} | {passed} | {len(failures)} | "
            f"{len(errors)} | {len(skipped)} | {markdown_escape(duration)}s |"
        ),
    ]

    skip_error = None
    expected_skips_value = os.environ.get("EXPECTED_SKIPS")
    if expected_skips_value is not None:
        try:
            expected_skips = int(expected_skips_value)
        except ValueError:
            skip_error = f"Invalid EXPECTED_SKIPS value: {expected_skips_value!r}"
        else:
            if len(skipped) != expected_skips:
                skip_error = (
                    f"Expected {expected_skips} skipped tests, found {len(skipped)}"
                )

    slowest = sorted(
        cases,
        key=lambda case: float(case.get("time", "0") or 0),
        reverse=True,
    )[:10]
    if slowest:
        lines.extend(
            ["", "<details>", "<summary>Slowest tests</summary>", "", "| Test | Time |"]
        )
        lines.append("| --- | ---: |")
        for case in slowest:
            test_name = f"{case.get('classname', '')}::{case.get('name', '')}".strip(
                ":"
            )
            lines.append(
                f"| `{markdown_escape(test_name)}` | "
                f"{markdown_escape(case.get('time', '0'))}s |"
            )
        lines.extend(["", "</details>"])

    unsuccessful = failures + errors
    if unsuccessful:
        lines.extend(["", "### Failures", ""])
        for case in unsuccessful[:20]:
            result = case.find("failure")
            if result is None:
                result = case.find("error")
            test_name = f"{case.get('classname', '')}::{case.get('name', '')}".strip(
                ":"
            )
            message = (
                result.get("message") if result is not None else None
            ) or "test failed"
            first_line = (
                message.strip().splitlines()[0] if message.strip() else "test failed"
            )
            lines.append(
                f"- `{markdown_escape(test_name)}`: {markdown_escape(first_line)}"
            )
            print(
                "::error title=JUnit test failure::"
                + workflow_command_escape(f"{test_name}: {first_line}"),
                file=sys.stderr,
            )

    if skip_error is not None:
        lines.extend(["", f"❌ {markdown_escape(skip_error)}"])
        print(
            "::error title=Unexpected skipped test count::"
            + workflow_command_escape(skip_error),
            file=sys.stderr,
        )

    append_summary(lines)
    return 1 if skip_error is not None else 0


if __name__ == "__main__":
    raise SystemExit(main())

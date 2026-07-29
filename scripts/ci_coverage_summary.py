#!/usr/bin/env python3

"""Render an LLVM coverage summary in the GitHub Actions job summary."""

from __future__ import annotations

import json
import os
import sys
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


def fail(message: str) -> int:
    append_summary(["## Coverage", "", f"Coverage summary unavailable: {message}"])
    print(
        f"::error title=Coverage summary unavailable::{workflow_command_escape(message)}",
        file=sys.stderr,
    )
    return 1


def percentage(summary: dict[str, object]) -> float:
    return float(summary["percent"])


def display_filename(filename: str) -> str:
    workspace = os.environ.get("GITHUB_WORKSPACE")
    if not workspace:
        return filename
    try:
        return str(Path(filename).relative_to(workspace))
    except ValueError:
        return filename


def main() -> int:
    if len(sys.argv) != 3:
        print(
            f"usage: {sys.argv[0]} <coverage-summary.json> <line-threshold>",
            file=sys.stderr,
        )
        return 2

    report_path = Path(sys.argv[1])
    try:
        threshold = float(sys.argv[2])
    except ValueError:
        return fail(f"invalid line threshold: {sys.argv[2]}")

    try:
        report = json.loads(report_path.read_text(encoding="utf-8"))
        data = report["data"]
        if len(data) != 1:
            return fail(f"expected one coverage dataset, found {len(data)}")
        totals = data[0]["totals"]
        files = data[0]["files"]
        lines_percent = percentage(totals["lines"])
    except (KeyError, TypeError, ValueError, OSError, json.JSONDecodeError) as error:
        return fail(f"could not parse {report_path}: {error}")

    passed = lines_percent >= threshold
    headroom = lines_percent - threshold
    gate = "Pass" if passed else "Fail"
    outcome = os.environ.get("COVERAGE_OUTCOME", "unknown")

    summary_lines = [
        "## Coverage",
        "",
        "| Metric | Covered | Total | Coverage |",
        "| --- | ---: | ---: | ---: |",
    ]
    for label, key in (
        ("Lines", "lines"),
        ("Functions", "functions"),
        ("Regions", "regions"),
    ):
        metric = totals[key]
        summary_lines.append(
            f"| {label} | {metric['covered']:,} | {metric['count']:,} | "
            f"{percentage(metric):.2f}% |"
        )

    summary_lines.extend(
        [
            "",
            "| Line threshold | Headroom | Gate |",
            "| ---: | ---: | --- |",
            f"| {threshold:.2f}% | {headroom:+.2f} points | {gate} |",
        ]
    )

    uncovered_files = []
    for file_report in files:
        file_lines = file_report["summary"]["lines"]
        missed = int(file_lines["count"]) - int(file_lines["covered"])
        if missed:
            uncovered_files.append(
                (
                    missed,
                    percentage(file_lines),
                    display_filename(file_report["filename"]),
                )
            )
    uncovered_files.sort(key=lambda item: (-item[0], item[1], item[2]))

    if uncovered_files:
        summary_lines.extend(
            [
                "",
                "<details>",
                "<summary>Files with the most uncovered lines</summary>",
                "",
                "| File | Uncovered lines | Coverage |",
                "| --- | ---: | ---: |",
            ]
        )
        for missed, percent, filename in uncovered_files[:10]:
            summary_lines.append(
                f"| `{markdown_escape(filename)}` | {missed:,} | {percent:.2f}% |"
            )
        summary_lines.extend(["", "</details>"])

    server = os.environ.get("GITHUB_SERVER_URL")
    repository = os.environ.get("GITHUB_REPOSITORY")
    run_id = os.environ.get("GITHUB_RUN_ID")
    if server and repository and run_id:
        run_url = f"{server}/{repository}/actions/runs/{run_id}"
        summary_lines.extend(
            [
                "",
                (
                    f"Download `coverage-reports` from the "
                    f"[workflow run]({run_url}) for the browsable HTML report, "
                    "Cobertura XML, LCOV, and LLVM summary JSON."
                ),
            ]
        )

    append_summary(summary_lines)
    print(
        f"::notice title=Coverage::{lines_percent:.2f}% lines; "
        f"{headroom:+.2f} points from the {threshold:.2f}% threshold"
    )

    if outcome == "success" and not passed:
        return fail(
            "the reported percentage disagrees with the successful threshold check"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

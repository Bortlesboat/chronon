#!/usr/bin/env python3
"""Compare packaged release binaries on holdout capture and replay workloads."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import random
import resource
import selectors
import statistics
import subprocess
import sys
import tarfile
import time
from contextlib import contextmanager
from pathlib import Path

CASES = (
    ("max-shallow", "stack", 3, "max", []),
    ("max-deep", "stack", 384, "max", []),
    ("max-changing", "churn", 37, "max", []),
    ("max-threads", "threads", 12, "max", []),
    ("max-uncached", "stack", 384, "max", ["--no-cache"]),
    ("max-blocking", "churn", 37, "max", ["--blocking"]),
    ("max-native", "native", 19, "max", ["--native"]),
    ("fixed-shallow", "stack", 3, "1000", []),
    ("fixed-changing", "churn", 37, "1000", []),
    ("fixed-threads", "threads", 12, "1000", []),
)
REPLAY_FORMATS = ("stackcollapse", "speedscope", "gecko", "chrometrace")


def sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def extract_binary(archive: Path, destination: Path) -> dict:
    with tarfile.open(archive, "r:gz") as stream:
        members = [
            m
            for m in stream.getmembers()
            if m.isfile() and Path(m.name).name == "chronon"
        ]
        if len(members) != 1:
            raise RuntimeError(f"expected one chronon binary in {archive}")
        destination.write_bytes(stream.extractfile(members[0]).read())
    destination.chmod(0o755)
    return {
        "archive_sha256": sha256(archive),
        "binary_sha256": sha256(destination),
        "binary_bytes": destination.stat().st_size,
        "version": subprocess.check_output(
            [destination, "--version"], text=True
        ).strip(),
    }


@contextmanager
def workload(kind: str, size: int, cpu: int | None):
    command = [
        sys.executable,
        "-u",
        str(Path(__file__).with_name("release_benchmark_workload.py")),
        kind,
        str(size),
    ]
    if cpu is not None:
        command.append(str(cpu))
    process = subprocess.Popen(command, stdout=subprocess.PIPE, text=True)
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(process.stdout, selectors.EVENT_READ)
            if (
                not selector.select(timeout=15)
                or process.stdout.readline().strip() != "ready"
            ):
                raise RuntimeError(f"{kind} workload did not become ready")
        yield process.pid
    finally:
        process.kill()
        process.wait()
        process.stdout.close()


def execute(binary: Path, arguments: list[str], log: Path) -> dict:
    # The Python workload is a sibling process and remains alive here. Its CPU
    # usage only enters RUSAGE_CHILDREN when workload() reaps it after the pair.
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    with log.open("w") as stream:
        result = subprocess.run(
            [binary, *arguments], stdout=stream, stderr=subprocess.STDOUT, timeout=180
        )
    elapsed = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if result.returncode:
        raise RuntimeError(f"command failed: {binary} {arguments}\n{log.read_text()}")
    return {
        "wall_seconds": elapsed,
        "cpu_seconds": after.ru_utime
        + after.ru_stime
        - before.ru_utime
        - before.ru_stime,
    }


def capture(
    binary: Path,
    pid: int,
    seconds: float,
    rate: str,
    flags: list[str],
    output: Path,
    format="stackcollapse",
) -> dict:
    row = execute(
        binary,
        [
            "run",
            "--pid",
            str(pid),
            "--duration",
            f"{seconds}s",
            "--rate",
            rate,
            "--format",
            format,
            "--output",
            str(output),
            "--quiet",
            *flags,
        ],
        output.with_suffix(".log"),
    )
    if not output.is_file() or not output.stat().st_size:
        raise RuntimeError(f"empty capture: {output}")
    if format == "stackcollapse":
        records = sum(
            int(line.rsplit(" ", 1)[1]) for line in output.read_text().splitlines()
        )
        if not records:
            raise RuntimeError(f"no samples: {output}")
        row.update(
            records=records,
            records_per_second=records / seconds,
            cpu_us_per_record=row["cpu_seconds"] * 1e6 / records,
        )
    return row


def summarize(rows: list[dict]) -> list[dict]:
    summary = []
    for case in sorted({row["case"] for row in rows}):
        selected = [row for row in rows if row["case"] == case]
        baseline = {
            row["repeat"]: row for row in selected if row["variant"] == "baseline"
        }
        candidate = {
            row["repeat"]: row for row in selected if row["variant"] == "candidate"
        }
        metrics = ["cpu_seconds", "wall_seconds"]
        if not case.startswith("replay-"):
            metrics += ["records_per_second", "cpu_us_per_record"]
        for metric in metrics:
            changes = [
                100 * (candidate[i][metric] / baseline[i][metric] - 1)
                for i in sorted(baseline)
            ]
            summary.append(
                {
                    "case": case,
                    "metric": metric,
                    "baseline_median": statistics.median(
                        row[metric] for row in baseline.values()
                    ),
                    "candidate_median": statistics.median(
                        row[metric] for row in candidate.values()
                    ),
                    "paired_change_percent": statistics.median(changes),
                    "paired_changes_percent": changes,
                }
            )
    return summary


def write_report(directory: Path, metadata: dict, summary: list[dict]) -> None:
    lines = [
        "Release PGO performance comparison",
        "",
        f"Target: {metadata['target']}. Python: {metadata['python'].splitlines()[0]}.",
        "Percentages are medians of paired changes. Ranges show all pairs.",
        "Capture CPU excludes the Python workload. Rates count records across all sampled threads.",
        "Fixed-rate cases request 1,000 Hz; achieved rates are reported alongside CPU microseconds per record.",
        "Replay CPU is seconds per invocation.",
        "",
        "| Case | Metric | Baseline | PGO | Change | Pair range |",
        "|---|---|---:|---:|---:|---:|",
    ]
    for row in summary:
        case, metric = row["case"], row["metric"]
        if case.startswith("replay-"):
            expected = ("cpu_seconds",)
        elif case.startswith("max-"):
            expected = ("records_per_second",)
        else:
            expected = ("records_per_second", "cpu_us_per_record")
        if metric not in expected:
            continue
        changes = row["paired_changes_percent"]
        lines.append(
            f"| {case} | {metric} | {row['baseline_median']:.4f} | {row['candidate_median']:.4f} | {row['paired_change_percent']:+.1f}% | {min(changes):+.1f}% to {max(changes):+.1f}% |"
        )
    lines += [
        "",
        "Shared CI runners can produce noisy timings. Review the paired observations before treating a small difference as a regression.",
        "",
    ]
    (directory / "report.md").write_text("\n".join(lines))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--seconds", type=float, default=3)
    parser.add_argument("--profiler-cpu", type=int)
    parser.add_argument("--workload-cpu", type=int)
    args = parser.parse_args()
    if args.repeats < 2 or args.seconds <= 0:
        parser.error("use at least two pairs and a positive capture duration")
    directory = args.output.resolve()
    directory.mkdir(parents=True, exist_ok=False)
    binaries = {name: directory / name for name in ("baseline", "candidate")}
    metadata = {
        "target": os.environ.get("TARGET", platform.machine()),
        "platform": platform.platform(),
        "python": sys.version,
        "repeats": args.repeats,
        "seconds": args.seconds,
        "binaries": {
            name: extract_binary(getattr(args, name), binary)
            for name, binary in binaries.items()
        },
    }
    if (
        metadata["binaries"]["baseline"]["version"]
        != metadata["binaries"]["candidate"]["version"]
    ):
        raise RuntimeError("baseline and candidate versions differ")
    if (
        metadata["binaries"]["baseline"]["binary_sha256"]
        == metadata["binaries"]["candidate"]["binary_sha256"]
    ):
        raise RuntimeError("baseline and candidate binaries are identical")
    if hasattr(os, "sched_getaffinity"):
        allowed = sorted(os.sched_getaffinity(0))
        if len(allowed) >= 2:
            if args.profiler_cpu is None:
                args.profiler_cpu = next(
                    cpu for cpu in allowed if cpu != args.workload_cpu
                )
            if args.workload_cpu is None:
                args.workload_cpu = next(
                    cpu for cpu in allowed if cpu != args.profiler_cpu
                )
        if args.profiler_cpu is not None:
            os.sched_setaffinity(0, {args.profiler_cpu})
    elif args.profiler_cpu is not None or args.workload_cpu is not None:
        parser.error("CPU affinity is unavailable on this platform")
    metadata.update(profiler_cpu=args.profiler_cpu, workload_cpu=args.workload_cpu)
    (directory / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")

    rows = []

    def save(row):
        rows.append(row)
        with (directory / "measurements.jsonl").open("a") as stream:
            stream.write(json.dumps(row) + "\n")

    rng = random.Random(20261011)
    for repeat in range(args.repeats):
        order = (
            ("baseline", "candidate") if repeat % 2 == 0 else ("candidate", "baseline")
        )
        cases = list(CASES)
        rng.shuffle(cases)
        for name, kind, size, rate, flags in cases:
            with workload(kind, size, args.workload_cpu) as pid:
                for variant in order:
                    seconds = args.seconds if rate == "max" else args.seconds * 5 / 3
                    output = directory / f"{repeat}-{name}-{variant}.folded"
                    row = capture(binaries[variant], pid, seconds, rate, flags, output)
                    row.update(case=name, repeat=repeat, variant=variant)
                    save(row)
                    output.unlink()
            print(
                f"completed capture pair {repeat + 1}/{args.repeats}: {name}",
                flush=True,
            )

    corpus = directory / "holdout.bin"
    with workload("churn", 53, args.workload_cpu) as pid:
        capture(
            binaries["baseline"],
            pid,
            max(10, args.seconds * 4),
            "max",
            [],
            corpus,
            "binary",
        )
    metadata["corpus_sha256"] = sha256(corpus)
    for format in REPLAY_FORMATS:
        expected_hash = None
        # Warm both executables and the shared input before measured replay.
        for variant in binaries:
            execute(
                binaries[variant],
                [
                    "replay",
                    str(corpus),
                    "--format",
                    format,
                    "--output",
                    str(directory / "warmup.out"),
                ],
                directory / f"warmup-{format}-{variant}.log",
            )
        for repeat in range(args.repeats):
            order = (
                ("baseline", "candidate")
                if repeat % 2 == 0
                else ("candidate", "baseline")
            )
            for variant in order:
                output = directory / "replay.out"
                output.unlink(missing_ok=True)
                row = execute(
                    binaries[variant],
                    [
                        "replay",
                        str(corpus),
                        "--format",
                        format,
                        "--output",
                        str(output),
                    ],
                    directory / f"{repeat}-replay-{format}-{variant}.log",
                )
                digest = sha256(output)
                if not output.stat().st_size or (
                    expected_hash is not None and digest != expected_hash
                ):
                    raise RuntimeError(f"empty or unequal {format} replay output")
                expected_hash = digest
                row.update(
                    case=f"replay-{format}",
                    repeat=repeat,
                    variant=variant,
                    output_sha256=digest,
                )
                save(row)
        print(f"completed replay pairs: {format}", flush=True)
    (directory / "replay.out").unlink()
    (directory / "warmup.out").unlink()
    summary = summarize(rows)
    (directory / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    (directory / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    write_report(directory, metadata, summary)
    print((directory / "report.md").read_text())


if __name__ == "__main__":
    main()

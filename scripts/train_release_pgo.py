#!/usr/bin/env python3
"""Exercise release hot paths and reject training runs that collect no samples."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

# Vary both the sampled workload and the profiler settings. Keep fixed-rate
# cases as well as maximum-rate cases so training includes scheduler waits.
CAPTURES = (
    ("python", "shallow", "max", "stackcollapse", []),
    ("deep", "deep", "max", "speedscope", []),
    ("uncached", "deep", "max", "stackcollapse", ["--no-cache"]),
    ("changing", "churn", "1k", "gecko", ["--opcodes"]),
    ("threads", "threads", "1k", "chrometrace", ["--mode", "all"]),
    ("blocking", "churn", "1k", "stackcollapse", ["--blocking"]),
    ("cpu", "churn", "1k", "flamegraph", ["--mode", "cpu"]),
    ("gil", "threads", "1k", "stackcollapse", ["--mode", "gil"]),
    ("native", "native", "max", "stackcollapse", ["--native"]),
    (
        "native-blocking",
        "threads",
        "1k",
        "stackcollapse",
        ["--native", "--blocking", "--native-all-threads"],
    ),
    (
        "native-exported",
        "native",
        "1k",
        "stackcollapse",
        ["--native", "--native-symbols", "dynsym"],
    ),
    ("native-only", "native", "1k", "stackcollapse", ["--native-only"]),
    ("binary", "churn", "max", "binary", []),
    (
        "binary-native",
        "native",
        "max",
        "binary",
        ["--native", "--binary-compression", "false"],
    ),
)
OUTPUT_EXTENSIONS = {
    "stackcollapse": "folded",
    "flamegraph": "svg",
    "speedscope": "json",
    "gecko": "json",
    "chrometrace": "pftrace",
    "binary": "bin",
}


def run(binary: Path, directory: Path, name: str, arguments: list[str]) -> str:
    print(f"PGO training: {name}", flush=True)
    command = [str(binary), *arguments]
    log = directory / f"{name}.log"
    with log.open("w") as stream:
        result = subprocess.run(
            command, stdout=stream, stderr=subprocess.STDOUT, timeout=90
        )
    output = log.read_text()
    if result.returncode:
        raise RuntimeError(f"{name} exited with {result.returncode}:\n{output}")
    return output


def capture_statistics(stderr: str) -> tuple[int, int]:
    for line in stderr.splitlines():
        if line.startswith("{"):
            stats = json.loads(line)
            if "sampling_stats_summary" in stats:
                records = stats["sampling_stats_summary"]["basic_statistics"][
                    "collected_records"
                ]
                cache = stats.get("unwinder_stats_summary", {}).get("frame_cache", {})
                return records, cache.get("frames_from_cache", 0)
    raise RuntimeError("training capture did not report sampling statistics")


def check_output(path: Path, format: str) -> None:
    if not path.is_file() or path.stat().st_size == 0:
        raise RuntimeError(f"training produced no output: {path}")
    if format == "stackcollapse":
        records = sum(
            int(line.rsplit(" ", 1)[1]) for line in path.read_text().splitlines()
        )
        if records == 0:
            raise RuntimeError(f"training produced no folded samples: {path}")


def train_pyroscope(binary: Path, directory: Path, workload: Path) -> int:
    uploads = []

    class Receiver(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()

        def do_POST(self):
            uploads.append(len(self.rfile.read(int(self.headers["Content-Length"]))))
            self.send_response(200)
            self.end_headers()

        def log_message(self, *args):
            pass

    # Exercise serialization and upload without depending on an external server.
    with ThreadingHTTPServer(("127.0.0.1", 0), Receiver) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            run(
                binary,
                directory,
                "pyroscope",
                [
                    "run",
                    "--duration",
                    "3s",
                    "--rate",
                    "1k",
                    "--format",
                    "pyroscope",
                    "--pyroscope-base-url",
                    f"http://127.0.0.1:{server.server_port}",
                    "--pyroscope-service-name",
                    "release-pgo",
                    "--pyroscope-upload-interval",
                    "1s",
                    "--pyroscope-max-retries",
                    "0",
                    "--startup-timeout",
                    "5s",
                    "--",
                    sys.executable,
                    str(workload),
                    "churn",
                ],
            )
        finally:
            server.shutdown()
            thread.join()
    if not uploads or not all(uploads):
        raise RuntimeError("Pyroscope training received no profile data")
    return len(uploads)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    if sys.version_info < (3, 15):
        parser.error("training requires Python 3.15 or newer for frame-cache support")
    binary = args.binary.resolve(strict=True)
    directory = args.directory.resolve()
    directory.mkdir(parents=True, exist_ok=False)
    workload = Path(__file__).with_name("pgo_workload.py").resolve()
    results = []
    corpora = []
    for name, kind, rate, format, flags in CAPTURES:
        output = directory / f"{name}.{OUTPUT_EXTENSIONS[format]}"
        stderr = run(
            binary,
            directory,
            name,
            [
                "run",
                "--duration",
                "3s",
                "--rate",
                rate,
                "--format",
                format,
                "--output",
                str(output),
                "--show-stats",
                "--stats-format",
                "json",
                "--startup-timeout",
                "5s",
                *flags,
                "--",
                sys.executable,
                str(workload),
                kind,
            ],
        )
        records, cached_frames = capture_statistics(stderr)
        if records == 0:
            raise RuntimeError(f"{name} collected no samples")
        check_output(output, format)
        results.append(
            {
                "case": name,
                "records": records,
                "cached_frames": cached_frames,
                "format": format,
                "rate": rate,
            }
        )
        if format == "binary":
            corpora.append(output)

    if not any(result["cached_frames"] for result in results):
        raise RuntimeError("PGO training did not exercise the Python frame cache")

    for corpus in corpora:
        for format in OUTPUT_EXTENSIONS:
            name = f"replay-{corpus.stem}-{format}"
            output = directory / f"{name}.{OUTPUT_EXTENSIONS[format]}"
            run(
                binary,
                directory,
                name,
                [
                    "replay",
                    str(corpus),
                    "--format",
                    format,
                    "--output",
                    str(output),
                ],
            )
            check_output(output, format)

    output = directory / "merged.json"
    run(
        binary,
        directory,
        "replay-merge",
        [
            "replay",
            *map(str, corpora),
            "--merge",
            "--merge-downsample",
            "2",
            "--opcodes",
            "--format",
            "gecko",
            "--output",
            str(output),
        ],
    )
    check_output(output, "gecko")
    uploads = train_pyroscope(binary, directory, workload)
    (directory / "summary.json").write_text(
        json.dumps(
            {
                "python": sys.version,
                "captures": results,
                "replay_formats": list(OUTPUT_EXTENSIONS),
                "pyroscope_uploads": uploads,
                "llvm_profile_file": os.environ.get("LLVM_PROFILE_FILE"),
            },
            indent=2,
        )
        + "\n"
    )


if __name__ == "__main__":
    main()

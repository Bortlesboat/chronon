"""Registry retries must preserve content and resume only absent packages."""

import hashlib
import importlib.util
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "publish_packages", Path(__file__).resolve().parents[1] / "publish_packages.py"
)
publish = importlib.util.module_from_spec(spec)
spec.loader.exec_module(publish)


class PublicationTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)

    def artifact(self, name, data=b"release"):
        path = self.directory / name
        path.write_bytes(data)
        return hashlib.sha256(data).hexdigest()

    def test_pypi_removes_only_identical_published_files(self):
        digest = self.artifact("existing.whl")
        self.artifact("pending.whl")
        release = {
            "urls": [{"filename": "existing.whl", "digests": {"sha256": digest}}]
        }
        with patch.object(publish, "registry_json", return_value=release):
            publish.prepare_pypi(self.directory, "0.17.0")
        self.assertEqual([p.name for p in self.directory.iterdir()], ["pending.whl"])

    def test_pypi_conflict_preserves_all_local_artifacts(self):
        digest = self.artifact("identical.whl")
        self.artifact("conflict.whl", b"different")
        release = {
            "urls": [
                {"filename": name, "digests": {"sha256": digest}}
                for name in ["identical.whl", "conflict.whl"]
            ]
        }
        with patch.object(publish, "registry_json", return_value=release):
            with self.assertRaisesRegex(SystemExit, "Published content differs"):
                publish.prepare_pypi(self.directory, "0.17.0")
        self.assertEqual(len(list(self.directory.iterdir())), 2)

    def cargo_metadata(self):
        return json.dumps(
            {
                "workspace_members": ["a", "b", "private"],
                "packages": [
                    {"id": name, "name": name, "version": "1.0.0", "publish": private}
                    for name, private in [("a", None), ("b", None), ("private", [])]
                ],
            }
        )

    def test_cargo_rate_limit_resumes_only_absent_packages(self):
        digests = {name: self.artifact(f"{name}-1.0.0.crate") for name in ["a", "b"]}
        published = set()

        def registry(url):
            name = url.split("/")[-2]
            return (
                {"version": {"checksum": digests[name]}} if name in published else None
            )

        def upload(command, **kwargs):
            if not published:
                published.add("a")
                return subprocess.CompletedProcess(
                    command, 101, "429 Too Many Requests"
                )
            self.assertEqual(command[-2:], ["--package", "b"])
            self.assertNotIn("a", command)
            published.add("b")
            return subprocess.CompletedProcess(command, 0, "Published b")

        with (
            patch.object(
                publish.subprocess, "check_output", return_value=self.cargo_metadata()
            ),
            patch.object(publish, "registry_json", side_effect=registry),
            patch.object(publish.subprocess, "run", side_effect=upload) as run,
            patch.object(publish.time, "sleep") as sleep,
        ):
            publish.publish_cargo(self.directory)
        self.assertEqual(run.call_count, 2)
        self.assertEqual(sum(call.args[0] for call in sleep.call_args_list), 600)

    def test_cargo_conflicting_checksum_prevents_any_upload(self):
        self.artifact("a-1.0.0.crate")
        self.artifact("b-1.0.0.crate")
        with (
            patch.object(
                publish.subprocess, "check_output", return_value=self.cargo_metadata()
            ),
            patch.object(
                publish,
                "registry_json",
                return_value={"version": {"checksum": "wrong"}},
            ),
            patch.object(publish.subprocess, "run") as run,
        ):
            with self.assertRaisesRegex(SystemExit, "Published content differs"):
                publish.publish_cargo(self.directory)
        run.assert_not_called()


if __name__ == "__main__":
    unittest.main()

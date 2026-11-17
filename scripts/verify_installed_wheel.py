"""Check the installed CLI, Python API, and Jupyter extension outside the source tree."""

import shutil
import subprocess
import sys
import tempfile
from importlib.metadata import version
from pathlib import Path

from IPython.terminal.interactiveshell import TerminalInteractiveShell

import chronon
from chronon import _native

assert chronon.__version__ == version("chronon-profiler")
assert "site-packages" in Path(chronon.__file__).parts
assert "site-packages" in Path(_native.__file__).parts
assert callable(chronon.is_python_process)
cli = shutil.which("chronon")
assert cli, "the wheel must install the native chronon command"
assert (
    subprocess.check_output([cli, "--version"], text=True).strip()
    == f"chronon {chronon.__version__}"
)
shell = TerminalInteractiveShell.instance()
shell.extension_manager.load_extension("chronon")
assert shell.find_cell_magic("profile")
# Stock CPython 3.12 lacks the debug offsets that live capture needs.
if sys.version_info < (3, 13):
    print("CLI and API installation passed. Live capture needs patched CPython 3.12.")
    sys.exit(0)
with tempfile.TemporaryDirectory() as directory:
    output = Path(directory) / "profile.bin"
    subprocess.run(
        [
            *(["sudo", "-n"] if sys.platform == "darwin" else []),
            cli,
            "run",
            "-f",
            "binary",
            "-o",
            str(output),
            "--",
            sys.executable,
            "-c",
            "import time; end = time.monotonic() + 1; "
            "exec('while time.monotonic() < end: sum(range(10000))')",
        ],
        check=True,
    )
    assert chronon.read_profile(str(output)).sample_count > 0
print(
    f"Installed CLI, Python API, and Jupyter extension passed for {chronon.__version__}"
)

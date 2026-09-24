"""Jupyter %%profile magic command."""

import os
import shutil
import tempfile
import threading
import time
from collections.abc import Callable
from typing import Any, cast

from . import profile_self
from ._native import read_profile
from .types import SamplingMode
from .visualization import render_heatmap_html

type MagicCallable = Callable[..., Any]
type MagicDecorator = Callable[[MagicCallable], MagicCallable]

try:
    from IPython.core.magic import Magics, cell_magic, magics_class
    from IPython.core.magic_arguments import argument, magic_arguments, parse_argstring
    from IPython.display import HTML, display

    HAS_IPYTHON = True
except ImportError:
    HAS_IPYTHON = False

    class Magics:
        pass

    def magics_class(cls: type[Any]) -> type[Any]:
        return cls

    def cell_magic(func: MagicCallable) -> MagicCallable:
        return func

    def _identity_decorator() -> MagicDecorator:
        def decorator(func: MagicCallable) -> MagicCallable:
            return func

        return decorator

    def magic_arguments() -> MagicDecorator:
        return _identity_decorator()

    def argument(*args: Any, **kwargs: Any) -> MagicDecorator:
        return _identity_decorator()

    def parse_argstring(func: MagicCallable, line: str) -> Any:
        return type(
            "Args",
            (),
            {
                "duration": None,
                "interval": 100,
                "opcodes": False,
                "subinterpreters": False,
                "mode": "wall",
                "output": None,
            },
        )()


_MagicsBase = cast(type[Any], Magics)


if HAS_IPYTHON:

    @magics_class
    class ProfileMagic(_MagicsBase):
        """IPython magic for profiling cell code with chronon."""

        _MIN_DURATION_SECS = 0.1
        _EXEC_START_DELAY_SECS = 0.01

        def _profile_duration_secs(self, args: Any) -> float | None:
            duration = args.duration
            if duration is None:
                return None
            return max(duration, self._MIN_DURATION_SECS)

        def _sampling_mode(self, mode: str) -> SamplingMode:
            mode_map = {
                "wall": SamplingMode.All,
                "cpu": SamplingMode.CpuOnly,
                "gil": SamplingMode.GilOnly,
                "exception": SamplingMode.Exception,
            }
            return mode_map.get(mode, SamplingMode.All)

        def _create_temp_source(self, cell: str) -> str:
            with tempfile.NamedTemporaryFile(
                mode="w", suffix=".py", delete=False
            ) as code_file:
                code_file.write(cell)
                return code_file.name

        def _create_temp_profile(self) -> str:
            with tempfile.NamedTemporaryFile(
                suffix=".chronon", delete=False
            ) as profile_file:
                return profile_file.name

        def _profile_context(self, args: Any, profile_path: str) -> Any:
            return profile_self(
                output=profile_path,
                duration_secs=self._profile_duration_secs(args),
                interval_us=args.interval,
                mode=self._sampling_mode(args.mode),
                opcodes=args.opcodes,
                subinterpreters=args.subinterpreters,
            )

        def _execute_cell(self, cell: str, code_path: str) -> None:
            # Ensure profiler worker has started before running target code.
            time.sleep(self._EXEC_START_DELAY_SECS)
            code_obj = compile(cell, code_path, "exec")
            exec(code_obj, self.shell.user_ns, self.shell.user_ns)  # noqa: S102

        def _copy_output_if_requested(
            self, profile_path: str, output: str | None
        ) -> None:
            if output is None:
                return
            shutil.copy(profile_path, output)
            print(f"Profile saved to {output}")

        def _render_profile(self, cell: str, code_path: str, profile_path: str) -> None:
            profile = read_profile(profile_path)
            html = render_heatmap_html(
                cell,
                profile,
                code_path,
                anchor_source_file=code_path,
                thread_id=threading.get_native_id(),
            )
            display(HTML(html))

        def _render_profile_safe(
            self, cell: str, code_path: str, profile_path: str, output: str | None
        ) -> None:
            try:
                self._render_profile(cell, code_path, profile_path)
            except OSError as exc:
                print(f"Chronon collected samples but failed to render profile: {exc}")
                print(f"Raw profile kept at: {output or profile_path}")

        def _safe_unlink(self, path: str) -> None:
            try:
                os.unlink(path)
            except OSError:
                pass

        @magic_arguments()
        @argument(
            "-d",
            "--duration",
            type=float,
            default=None,
            help="Maximum profiling duration in seconds; omitted means profile until the cell finishes",
        )
        @argument(
            "-i",
            "--interval",
            type=int,
            default=100,
            help="Sample interval in microseconds (default: 100)",
        )
        @argument(
            "--subinterpreters",
            action="store_true",
            help="Include Python subinterpreters",
        )
        @argument(
            "--opcodes",
            action="store_true",
            help="Enable bytecode/opcode collection (reserved for future use)",
        )
        @argument(
            "-m",
            "--mode",
            type=str,
            default="wall",
            choices=["wall", "cpu", "gil", "exception"],
            help="Sampling mode: wall (all threads), cpu (on-CPU only), gil (GIL holder), exception (threads with exceptions)",
        )
        @argument(
            "-o",
            "--output",
            type=str,
            default=None,
            help="Save profile to file instead of deleting",
        )
        @cell_magic
        def profile(self, line: str, cell: str) -> None:
            """
            Profile the cell while running in the current notebook kernel process.
            Profiling stops when the cell finishes or the maximum duration is reached.
            """
            args = parse_argstring(self.profile, line)

            code_path = self._create_temp_source(cell)
            profile_path = self._create_temp_profile()

            try:
                profile_context = self._profile_context(args, profile_path)
                with profile_context:
                    self._execute_cell(cell, code_path)

                result = profile_context.result
                if result.sample_count <= 0 or not os.path.exists(profile_path):
                    print(
                        "No samples collected (workload may have finished too quickly)"
                    )
                    return

                self._copy_output_if_requested(profile_path, args.output)
                self._render_profile_safe(cell, code_path, profile_path, args.output)

            finally:
                self._safe_unlink(code_path)
                if not args.output:
                    self._safe_unlink(profile_path)
else:

    class ProfileMagic:
        """Stub ProfileMagic when IPython is not available."""


def load_ipython_extension(ipython: Any) -> None:
    """Load the extension."""
    if HAS_IPYTHON:
        ipython.register_magics(ProfileMagic)
    else:
        raise ImportError(
            "IPython is required for the chronon magic. Install with: pip install ipython"
        )


def unload_ipython_extension(ipython: Any) -> None:
    """Unload the extension."""

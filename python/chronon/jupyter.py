"""
Jupyter %%profile magic command.

Usage:
    %%profile
    def fib(n):
        if n < 2: return n
        return fib(n-1) + fib(n-2)
    fib(30)

The cell code runs in a subprocess, profiled by chronon from the main process.
Results are displayed as a heatmap-colored source code view.
"""

import os
import sys
import socket
import subprocess
import tempfile
import time
from typing import Optional

try:
    from IPython.core.magic import Magics, magics_class, cell_magic
    from IPython.core.magic_arguments import argument, magic_arguments, parse_argstring
    from IPython.display import display, HTML
    HAS_IPYTHON = True
except ImportError:
    HAS_IPYTHON = False
    # Provide stub classes for when IPython is not available
    class Magics:
        pass
    def magics_class(cls):
        return cls
    def cell_magic(func):
        return func
    def magic_arguments():
        def decorator(func):
            return func
        return decorator
    def argument(*args, **kwargs):
        def decorator(func):
            return func
        return decorator
    def parse_argstring(func, line):
        return type('Args', (), {'duration': 30.0, 'interval': 100, 'native': False, 'blocking': False, 'opcodes': False, 'mode': 'wall', 'output': None})()

from chronon._native import profile_pid, read_profile, SamplingMode
from chronon.visualization import render_heatmap_html


# Socket protocol constants
_READY_MESSAGE = b"ready"
_START_MESSAGE = b"start"
_SOCKET_TIMEOUT = 5.0


def _create_sync_server() -> tuple[socket.socket, int]:
    """Create a TCP server socket for synchronization."""
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("127.0.0.1", 0))  # Bind to random available port
    server.listen(1)
    server.settimeout(_SOCKET_TIMEOUT)
    _, port = server.getsockname()
    return server, port


def _generate_wrapper_code(code_path: str, sync_port: int) -> str:
    """Generate wrapper code that synchronizes with parent before running user code."""
    return f'''
import os
import sys
import socket
import types

_READY_MESSAGE = b"ready"
_START_MESSAGE = b"start"
_SOCKET_TIMEOUT = 5.0
_MAX_RETRIES = 3

def _signal_and_wait(sync_port):
    """Signal readiness and wait for start command."""
    for attempt in range(_MAX_RETRIES):
        try:
            sock = socket.create_connection(("127.0.0.1", sync_port), timeout=_SOCKET_TIMEOUT)
            sock.send(_READY_MESSAGE)
            # Wait for start signal
            data = sock.recv(16)
            sock.close()
            if data == _START_MESSAGE:
                return True
        except (socket.error, OSError) as e:
            if attempt < _MAX_RETRIES - 1:
                import time
                time.sleep(0.1 * (2 ** attempt))
    return False

# Signal readiness and wait for profiler
if not _signal_and_wait({sync_port}):
    print("Warning: Could not synchronize with profiler", file=sys.stderr)

# Set up proper execution environment
script_path = {repr(code_path)}
sys.argv = [script_path]

# Execute the user's code
with open(script_path, 'rb') as f:
    source_code = f.read()

main_module = types.ModuleType("__main__")
main_module.__file__ = script_path
main_module.__builtins__ = __builtins__
sys.modules['__main__'] = main_module

code = compile(source_code, script_path, 'exec')
exec(code, main_module.__dict__)
'''


if HAS_IPYTHON:
    @magics_class
    class ProfileMagic(Magics):
        """IPython magic for profiling cell code with chronon."""

        @magic_arguments()
        @argument(
            '-d', '--duration', type=float, default=30.0,
            help='Maximum profiling duration in seconds (default: 30)'
        )
        @argument(
            '-i', '--interval', type=int, default=100,
            help='Sample interval in microseconds (default: 100)'
        )
        @argument(
            '--native', action='store_true',
            help='Enable native stack unwinding'
        )
        @argument(
            '--blocking', action='store_true',
            help='Enable blocking mode (more accurate but slower)'
        )
        @argument(
            '--opcodes', action='store_true',
            help='Enable bytecode/opcode collection (reserved for future use)'
        )
        @argument(
            '-m', '--mode', type=str, default='wall',
            choices=['wall', 'cpu', 'gil', 'exception'],
            help='Sampling mode: wall (all threads), cpu (on-CPU only), gil (GIL holder), exception (threads with exceptions)'
        )
        @argument(
            '-o', '--output', type=str, default=None,
            help='Save profile to file instead of deleting'
        )
        @cell_magic
        def profile(self, line: str, cell: str) -> None:
            """
            Profile the cell code and display results as a heatmap.

            The cell code is executed in a subprocess while chronon
            profiles it from the main process.
            """
            args = parse_argstring(self.profile, line)

            # Create temp file for the code
            with tempfile.NamedTemporaryFile(
                mode='w', suffix='.py', delete=False
            ) as code_file:
                code_file.write(cell)
                code_path = code_file.name

            # Create temp file for profile output
            with tempfile.NamedTemporaryFile(
                suffix='.chronon', delete=False
            ) as profile_file:
                profile_path = profile_file.name

            # Create synchronization server
            server_sock, sync_port = _create_sync_server()

            # Create wrapper script
            wrapper_code = _generate_wrapper_code(code_path, sync_port)
            wrapper_path = code_path + '.wrapper.py'
            with open(wrapper_path, 'w') as f:
                f.write(wrapper_code)

            client_sock = None
            proc = None

            try:
                # Start subprocess with wrapper
                proc = subprocess.Popen(
                    [sys.executable, wrapper_path],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                )

                # Wait for subprocess to connect and signal ready
                try:
                    client_sock, _ = server_sock.accept()
                    client_sock.settimeout(_SOCKET_TIMEOUT)
                    data = client_sock.recv(16)

                    if data != _READY_MESSAGE:
                        print("Unexpected message from subprocess")
                        return
                except socket.timeout:
                    print("Timeout waiting for subprocess to be ready")
                    if proc.poll() is None:
                        proc.kill()
                    return

                pid = proc.pid

                # Signal subprocess to start executing user code
                client_sock.send(_START_MESSAGE)
                client_sock.close()
                client_sock = None

                # Small delay to let subprocess start executing
                time.sleep(0.01)

                # Profile the subprocess
                sample_count = 0

                # Convert mode string to SamplingMode enum
                mode_map = {
                    'wall': SamplingMode.All,
                    'cpu': SamplingMode.CpuOnly,
                    'gil': SamplingMode.GilOnly,
                    'exception': SamplingMode.Exception,
                }
                sampling_mode = mode_map.get(args.mode, SamplingMode.All)

                try:
                    sample_count = profile_pid(
                        pid=pid,
                        output_path=profile_path,
                        duration_secs=args.duration,
                        sample_interval_us=args.interval,
                        mode=sampling_mode,
                        native=args.native,
                        blocking=args.blocking,
                        opcodes=args.opcodes,
                    )
                except Exception as e:
                    # Process may have finished, that's OK
                    pass

                # Wait for subprocess to complete
                try:
                    stdout, stderr = proc.communicate(timeout=args.duration + 5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    stdout, stderr = proc.communicate()

                # Print subprocess output
                if stdout:
                    print(stdout.decode())
                if stderr:
                    print(stderr.decode(), file=sys.stderr)

                # Read and display profile
                if sample_count > 0 and os.path.exists(profile_path):
                    profile = read_profile(profile_path)

                    if args.output:
                        # Save to file
                        import shutil
                        shutil.copy(profile_path, args.output)
                        print(f"Profile saved to {args.output}")

                    # Display heatmap
                    html = render_heatmap_html(cell, profile, code_path)
                    display(HTML(html))
                else:
                    print("No samples collected (process may have finished too quickly)")

            finally:
                # Cleanup
                if client_sock:
                    try:
                        client_sock.close()
                    except:
                        pass
                server_sock.close()

                if proc and proc.poll() is None:
                    proc.kill()

                for path in [code_path, wrapper_path]:
                    try:
                        os.unlink(path)
                    except OSError:
                        pass
                if not args.output:
                    try:
                        os.unlink(profile_path)
                    except OSError:
                        pass
else:
    # Stub class when IPython is not available
    class ProfileMagic:
        """Stub ProfileMagic when IPython is not available."""
        pass


def load_ipython_extension(ipython):
    """Load the extension."""
    if HAS_IPYTHON:
        ipython.register_magics(ProfileMagic)
    else:
        raise ImportError("IPython is required for the chronon magic. Install with: pip install ipython")


def unload_ipython_extension(ipython):
    """Unload the extension."""
    pass

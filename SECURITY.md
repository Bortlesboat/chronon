# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through
[GitHub security advisories](https://github.com/hudson-trading/chronon/security/advisories/new).
Do not open a public issue for them.

Include the Chronon version (`chronon --version`), the platform, the target
Python version, and the steps to reproduce. Only the latest release receives
security fixes.

## Scope

Chronon reads the memory of the processes it profiles, suspends their threads,
and writes one frame-cache field into each CPython thread state. That needs
ptrace access on Linux or task-port access on macOS, the same privileges GDB
and LLDB need, and Chronon adds no way to gain them. It follows the
[threat model of CPython's remote debugging support](https://docs.python.org/3/howto/remote_debugging.html#security-and-threat-model),
so these are not security vulnerabilities:

- Anything that first needs the privileges to attach. Whoever holds them can
  already read the target's memory and inject code with a debugger. This
  covers reading the memory, stacks, local variables, and system call
  arguments of a process the operator is allowed to trace.
- Crashes, memory errors, or wrong output when the target process is corrupted
  or controlled by an attacker. Chronon has to trust that the memory it reads
  is well formed.
- The same failures on a malicious input file, such as a crafted profile,
  executable, or debug-information file.
- Further impact shown from a target process that is already compromised.
- Running the command given to `chronon run` with the privileges of the
  invoking user.
- Recording the command line, host name, and user name in profiles, and
  sending profile data to the Pyroscope server the operator configures.

Fixes that make Chronon more robust in these cases are welcome as ordinary
issues and pull requests.

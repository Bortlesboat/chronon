# Benchmarks

These Divan benchmarks measure stack capture, locals, dumps, collectors, and file replay through the Chronon library APIs.

```sh
export CHRONON_BENCH_PYTHON=/path/to/python3.15
cargo bench --bench integration
cargo bench --bench integration -- 'locals::'
```

Use `-- --list` to show all cases. Use `-- --test` for a quick check.
Add `--features bench-alloc` before `--` to measure allocations in the benchmark thread.

On macOS, live capture needs profiling permissions and signed executables.

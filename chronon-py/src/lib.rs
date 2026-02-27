//! PyO3 bindings that expose the chronon profiler to Python as the `_native`
//! extension module.
//!
//! The main entry points are `profile_pid()` for one-shot profiling and the
//! `Profiler` class for repeated sampling.  After capture, load a saved
//! `.chronon` file with `read_profile()` to get a `Profile` you can query.
//!
//! # Quick start
//!
//! ```python
//! import _native
//!
//! pid = 12345
//! if not _native.is_python_process(pid):
//!     raise SystemExit(f"PID {pid} is not a Python process")
//!
//! opts = _native.ProfilePidOptions(
//!     duration_secs=3.0,
//!     sample_interval_us=1000,
//!     native=True,
//! )
//! n_samples = _native.profile_pid(pid, "run.chronon", opts)
//! print(f"Collected {n_samples} samples")
//!
//! profile = _native.read_profile("run.chronon")
//! print(f"Python {profile.python_version}, {profile.sample_count} samples")
//! print(f"Duration: {profile.total_duration_us() / 1e6:.2f}s")
//! ```
//!
//! # Live profiling
//!
//! ```python
//! import _native
//!
//! profiler = _native.Profiler(pid=12345, native=False, mode=_native.SamplingMode.All)
//! major, minor, micro = profiler.python_version()
//! print(f"Attached to Python {major}.{minor}.{micro}")
//!
//! threads = profiler.sample()
//! for thread in threads:
//!     tid = thread["id"]
//!     has_gil = thread["has_gil"]
//!     on_cpu = thread["on_cpu"]
//!     print(f"  Thread {tid} (GIL={has_gil}, CPU={on_cpu})")
//!     for frame in thread["frames"]:
//!         print(f"    {frame['function']} ({frame['file']}:{frame['line']})")
//! ```
//!
//! # Profile analysis
//!
//! ```python
//! import _native
//!
//! profile = _native.read_profile("run.chronon")
//!
//! for (file, func, line), time_us in profile.function_times().items():
//!     print(f"  {func} ({file}:{line}): {time_us / 1000:.1f} ms")
//!
//! for (file, line), time_us in profile.line_self_times().items():
//!     print(f"  {file}:{line}: {time_us / 1000:.1f} ms self")
//!
//! stats = profile.runtime_stats()
//! print(f"  Total samples: {stats['total_samples']}")
//! print(f"  GIL held:      {stats['gil_held']}")
//! print(f"  On CPU:        {stats['on_cpu']}")
//! print(f"  In GC:         {stats['gc_samples']}")
//! print(f"  Exceptions:    {stats['has_exception']}")
//!
//! for stack_str, count in profile.collapsed_stacks().items():
//!     print(f"{stack_str} {count}")
//!
//! for sample in profile.samples():
//!     if sample.has_gil and sample.frames:
//!         top = sample.frames[0]
//!         print(f"GIL holder: {top.function} at {top.file}:{top.line}")
//! ```
//!
//! # Opcode-level analysis
//!
//! ```python
//! import _native
//!
//! profile = _native.read_profile("run.chronon")
//!
//! if profile.has_opcodes():
//!     positions = profile.opcode_positions("worker.py")
//!     for line, opcodes in positions.items():
//!         for opcode, info in opcodes.items():
//!             print(f"  line {line}, opcode {opcode}: {info['count']} hits")
//!
//!     for (file, line, opcode), count in profile.opcode_counts().items():
//!         print(f"  {file}:{line} op={opcode} count={count}")
//! ```
use pyo3::prelude::*;

mod error;
mod profiler;
mod profiler_common;
mod profiler_internal;
mod profiler_types;
mod reader;
mod thread_flags;

/// Python module for chronon profiler.
#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<profiler_common::Profiler>()?;
    m.add_class::<profiler_types::SamplingMode>()?;
    m.add_class::<profiler_types::JobState>()?;
    m.add_class::<profiler_types::ProfileRunResult>()?;
    m.add_class::<profiler_types::ProfileProcessJob>()?;
    m.add_class::<profiler_types::SampleRecord>()?;
    m.add_class::<profiler_types::ProcessRecordStream>()?;
    m.add_class::<profiler_types::FrameSnapshot>()?;
    m.add_class::<profiler_types::ThreadSnapshot>()?;
    m.add_function(wrap_pyfunction!(profiler::profile_process, m)?)?;
    m.add_function(wrap_pyfunction!(profiler::stream_process, m)?)?;
    m.add_function(wrap_pyfunction!(profiler::is_python_process, m)?)?;

    m.add_class::<reader::Profile>()?;
    m.add_class::<reader::Sample>()?;
    m.add_class::<reader::SampleIter>()?;
    m.add_class::<reader::Frame>()?;
    m.add_class::<reader::FrameIter>()?;
    m.add_class::<reader::CollapsedStack>()?;
    m.add_class::<reader::OpcodePosition>()?;
    m.add_class::<reader::LineOpcodeStat>()?;
    m.add_class::<reader::RuntimeStats>()?;
    m.add_class::<reader::HeatmapData>()?;
    m.add_function(wrap_pyfunction!(reader::read_profile, m)?)?;

    Ok(())
}

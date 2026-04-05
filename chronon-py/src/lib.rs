//! PyO3 bindings that expose the chronon profiler to Python as the `_native`
//! extension module.
//!
//! The main entry points are `profile_process()` for process capture and the
//! `Profiler` class for repeated live sampling. After capture, load a saved
//! binary profile (`.chronon` or `.bin`) with `read_profile()` to get a
//! `Profile` you can query.
//!
//! # Quick start
//!
//! ```python
//! import chronon
//!
//! pid = 12345
//! if not chronon.is_python_process(pid):
//!     raise SystemExit(f"PID {pid} is not a Python process")
//!
//! job = chronon.profile_process(
//!     pid,
//!     "run.chronon",
//!     duration_secs=3.0,
//!     sample_interval_us=1000,
//!     native=True,
//! )
//! result = job.wait()
//! print(f"Collected {result.sample_count} samples")
//!
//! profile = chronon.read_profile("run.chronon")
//! print(f"Python {profile.python_version}, {profile.sample_count} samples")
//! ```
//!
//! # Live profiling
//!
//! ```python
//! import chronon
//!
//! profiler = chronon.Profiler(pid=12345, native=False, mode=chronon.SamplingMode.All)
//! major, minor, micro = profiler.python_version()
//! print(f"Attached to Python {major}.{minor}.{micro}")
//!
//! threads = profiler.sample()
//! for thread in threads:
//!     tid = thread.id
//!     has_gil = thread.has_gil
//!     on_cpu = thread.on_cpu
//!     print(f"  Thread {tid} (GIL={has_gil}, CPU={on_cpu})")
//!     for frame in thread.frames:
//!         print(f"    {frame.function} ({frame.file}:{frame.line})")
//! ```
//!
//! # Profile iteration
//!
//! ```python
//! import chronon
//!
//! profile = chronon.read_profile("run.chronon")
//!
//! for sample in profile:
//!     if sample.has_gil and len(sample):
//!         top = sample[0]
//!         print(f"GIL holder: {top.function} at {top.file}:{top.line}")
//! ```
//!
//! # Jupyter heatmap data
//!
//! ```python
//! import chronon
//!
//! profile = chronon.read_profile("run.chronon")
//!
//! data = profile._heatmap_data("/tmp/code.py")
//! print(data.runtime_stats.total_samples)
//! print(data.cumulative_line_times)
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
    m.add_function(wrap_pyfunction!(profiler::profile_process, m)?)?;
    m.add_function(wrap_pyfunction!(profiler::stream_process, m)?)?;
    m.add_function(wrap_pyfunction!(profiler::is_python_process, m)?)?;
    m.add_function(wrap_pyfunction!(reader::read_profile, m)?)?;

    let types = PyModule::new(m.py(), "types")?;
    types.add_class::<profiler_common::Profiler>()?;
    types.add_class::<profiler_types::SamplingMode>()?;
    types.add_class::<profiler_types::JobState>()?;
    types.add_class::<profiler_types::ProfileRunResult>()?;
    types.add_class::<profiler_types::ProfileProcessJob>()?;
    types.add_class::<profiler_types::SampleRecord>()?;
    types.add_class::<profiler_types::ProcessRecordStream>()?;
    types.add_class::<profiler_types::FrameSnapshot>()?;
    types.add_class::<profiler_types::ThreadSnapshot>()?;
    types.add_class::<reader::Profile>()?;
    types.add_class::<reader::Sample>()?;
    types.add_class::<reader::SampleIter>()?;
    types.add_class::<reader::Frame>()?;
    types.add_class::<reader::FrameIter>()?;
    types.add_class::<reader::CollapsedStack>()?;
    types.add_class::<reader::OpcodePosition>()?;
    types.add_class::<reader::LineOpcodeStat>()?;
    types.add_class::<reader::RuntimeStats>()?;
    types.add_class::<reader::HeatmapData>()?;
    m.add_submodule(&types)?;

    Ok(())
}

//! Python runtime discovery, version probing, and dispatch helpers.

mod search;
mod version;
mod version_probe;

#[cfg(target_os = "linux")]
pub use search::dump_runtime_search_diagnostics;
pub use search::get_py_runtime_address;
#[cfg(target_os = "linux")]
pub use search::get_py_runtime_address_from_core;
#[cfg(target_os = "linux")]
pub use search::get_py_runtime_address_with_process;
#[cfg(target_os = "macos")]
pub use search::{locate_py_runtime, PyRuntimeLocation};
pub use version::PythonRuntime;
pub use version_probe::{
    detect_live_python_version, detect_python_version_from_executable, DetectedPythonVersion,
};

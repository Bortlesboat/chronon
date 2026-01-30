//! Python runtime detection, search, and version dispatch.

pub mod search;
pub mod version;

pub use search::get_py_runtime_address;
pub use version::PythonRuntime;

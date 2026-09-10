//! Shared Python getters for sampled thread-state flags.

use chronon::ThreadStatus;

#[inline]
pub(crate) const fn py_bool(b: bool) -> &'static str {
    if b {
        "True"
    } else {
        "False"
    }
}

#[inline]
pub(crate) fn repr_fields(status: ThreadStatus) -> String {
    format!(
        "has_gil={}, on_cpu={}, cpu_unknown={}, gil_requested={}, has_exception={}, in_gc={}",
        py_bool(status.contains(ThreadStatus::HAS_GIL)),
        py_bool(status.contains(ThreadStatus::ON_CPU)),
        py_bool(status.contains(ThreadStatus::UNKNOWN)),
        py_bool(status.contains(ThreadStatus::GIL_REQUESTED)),
        py_bool(status.contains(ThreadStatus::HAS_EXCEPTION)),
        py_bool(status.contains(ThreadStatus::IN_GC))
    )
}

macro_rules! impl_thread_flag_getters {
    ($ty:ty, $($status:ident).+; $($methods:tt)*) => {
        #[pymethods]
        impl $ty {
            #[getter]
            fn has_gil(&self) -> bool {
                self.$($status).+.contains(ThreadStatus::HAS_GIL)
            }

            #[getter]
            fn on_cpu(&self) -> bool {
                self.$($status).+.contains(ThreadStatus::ON_CPU)
            }

            #[getter]
            fn cpu_unknown(&self) -> bool {
                self.$($status).+.contains(ThreadStatus::UNKNOWN)
            }

            #[getter]
            fn gil_requested(&self) -> bool {
                self.$($status).+.contains(ThreadStatus::GIL_REQUESTED)
            }

            #[getter]
            fn has_exception(&self) -> bool {
                self.$($status).+.contains(ThreadStatus::HAS_EXCEPTION)
            }

            #[getter]
            fn in_gc(&self) -> bool {
                self.$($status).+.contains(ThreadStatus::IN_GC)
            }

            $($methods)*
        }
    };
}

pub(crate) use impl_thread_flag_getters;

use chronon_formats::collectors::binary_format::StatusFlags;

#[inline]
pub(crate) const fn py_bool(b: bool) -> &'static str {
    if b {
        "True"
    } else {
        "False"
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ThreadFlags {
    pub(crate) has_gil: bool,
    pub(crate) on_cpu: bool,
    pub(crate) cpu_unknown: bool,
    pub(crate) gil_requested: bool,
    pub(crate) has_exception: bool,
    pub(crate) in_gc: bool,
}

impl ThreadFlags {
    #[inline]
    pub(crate) fn from_api(status: chronon::ApiThreadStatus) -> Self {
        Self {
            has_gil: status.has_gil(),
            on_cpu: status.is_on_cpu(),
            cpu_unknown: status.is_unknown(),
            gil_requested: status.gil_requested(),
            has_exception: status.has_exception(),
            in_gc: status.in_gc(),
        }
    }

    #[inline]
    pub(crate) fn from_binary(status: StatusFlags) -> Self {
        Self {
            has_gil: status.contains(StatusFlags::HAS_GIL),
            on_cpu: status.contains(StatusFlags::ON_CPU),
            cpu_unknown: status.contains(StatusFlags::UNKNOWN),
            gil_requested: status.contains(StatusFlags::GIL_REQUESTED),
            has_exception: status.contains(StatusFlags::HAS_EXCEPTION),
            in_gc: status.contains(StatusFlags::IN_GC),
        }
    }

    #[inline]
    pub(crate) fn repr_fields(self) -> String {
        format!(
            "has_gil={}, on_cpu={}, cpu_unknown={}, gil_requested={}, has_exception={}, in_gc={}",
            py_bool(self.has_gil),
            py_bool(self.on_cpu),
            py_bool(self.cpu_unknown),
            py_bool(self.gil_requested),
            py_bool(self.has_exception),
            py_bool(self.in_gc)
        )
    }
}

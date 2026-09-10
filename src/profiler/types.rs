//! Profiler-level value types shared by executable workflows.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Capture backend used for one profiling session.
pub(crate) enum CaptureEngine {
    #[default]
    Direct,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Perf { include_kernel: bool },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Python-only, mixed Python/native, or native-only stack collection.
pub(crate) enum StackMode {
    #[default]
    Python,
    Hybrid,
    NativeOnly,
}

/// Exact Python version stored in output profile headers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct PythonVersion {
    pub(crate) major: u8,
    pub(crate) minor: u8,
    pub(crate) micro: u8,
}

impl PythonVersion {
    pub(crate) fn as_tuple(self) -> (u8, u8, u8) {
        (self.major, self.minor, self.micro)
    }
}

impl From<(u8, u8, u8)> for PythonVersion {
    fn from((major, minor, micro): (u8, u8, u8)) -> Self {
        Self {
            major,
            minor,
            micro,
        }
    }
}

impl TryFrom<(u32, u32, u32)> for PythonVersion {
    type Error = chronon::Error;

    fn try_from((major, minor, micro): (u32, u32, u32)) -> Result<Self, Self::Error> {
        Ok(Self {
            major: u8::try_from(major).map_err(|_| {
                chronon::Error::PythonVersionComponentOutOfRange {
                    component: "major",
                    value: major,
                }
            })?,
            minor: u8::try_from(minor).map_err(|_| {
                chronon::Error::PythonVersionComponentOutOfRange {
                    component: "minor",
                    value: minor,
                }
            })?,
            micro: u8::try_from(micro).map_err(|_| {
                chronon::Error::PythonVersionComponentOutOfRange {
                    component: "micro",
                    value: micro,
                }
            })?,
        })
    }
}

impl std::fmt::Display for PythonVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.micro)
    }
}

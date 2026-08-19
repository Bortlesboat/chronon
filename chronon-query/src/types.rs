use anyhow::{Context, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub(crate) struct StackId(i64);

impl StackId {
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }

    pub(crate) fn from_index(index: usize) -> Result<Self> {
        Ok(Self(usize_to_i64(index, "stack ID")?))
    }

    pub(crate) fn index(self) -> Result<usize> {
        usize::try_from(self.0).context("stack ID does not fit usize")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TopSort {
    SelfTime,
    Cumulative,
}

impl TopSort {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelfTime => "self",
            Self::Cumulative => "cumulative",
        }
    }
}

pub(crate) fn u64_to_i64(value: u64, name: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{name} does not fit in SQLite INTEGER"))
}

pub(crate) fn usize_to_i64(value: usize, name: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{name} does not fit in SQLite INTEGER"))
}

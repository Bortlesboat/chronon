#[cfg(test)]
use std::iter::Sum;
use std::ops::AddAssign;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
/// Saturating microseconds used for window arithmetic.
pub(in crate::collectors) struct Micros(pub(in crate::collectors) u64);

impl Micros {
    #[cfg(feature = "pyroscope")]
    pub(in crate::collectors) const ZERO: Self = Self(0);

    #[cfg(feature = "pyroscope")]
    pub(in crate::collectors) fn get(self) -> u64 {
        self.0
    }

    #[cfg(feature = "pyroscope")]
    pub(in crate::collectors) fn saturating_add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }

    pub(in crate::collectors) fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }

    #[cfg(feature = "pyroscope")]
    pub(in crate::collectors) fn scale(self, factor: u64) -> Self {
        Self(self.0.saturating_mul(factor))
    }

    #[cfg(feature = "pyroscope")]
    pub(in crate::collectors) fn align_down(self, interval: Micros) -> Micros {
        let interval = interval.0.max(1);
        Micros(self.0 / interval * interval)
    }

    pub(in crate::collectors) fn as_nanos(self) -> Nanos {
        Nanos(i64::try_from(self.0.saturating_mul(1_000)).unwrap_or(i64::MAX))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
/// Saturating signed nanoseconds used by pprof sample values.
pub(in crate::collectors) struct Nanos(pub(in crate::collectors) i64);

impl Nanos {
    pub(in crate::collectors) fn get(self) -> i64 {
        self.0
    }

    pub(in crate::collectors) fn is_positive(self) -> bool {
        self.0 > 0
    }
}

impl AddAssign for Nanos {
    fn add_assign(&mut self, other: Self) {
        self.0 = self.0.saturating_add(other.0);
    }
}

#[cfg(test)]
impl Sum for Nanos {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |mut total, value| {
            total += value;
            total
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
/// Zero-based frame index scoped to an interner or compacted upload window.
pub(in crate::collectors) struct FrameId(pub(in crate::collectors) u32);

impl FrameId {
    pub(in crate::collectors) fn index(self) -> usize {
        self.0 as usize
    }
}

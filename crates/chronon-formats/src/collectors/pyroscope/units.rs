#[cfg(test)]
use std::iter::Sum;
use std::ops::AddAssign;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
/// Saturating microseconds used for window arithmetic.
pub(super) struct Micros(pub(super) u64);

impl Micros {
    pub(super) const ZERO: Self = Self(0);

    pub(super) fn get(self) -> u64 {
        self.0
    }

    pub(super) fn saturating_add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }

    pub(super) fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }

    pub(super) fn scale(self, factor: u64) -> Self {
        Self(self.0.saturating_mul(factor))
    }

    pub(super) fn align_down(self, interval: Micros) -> Micros {
        let interval = interval.0.max(1);
        Micros(self.0 / interval * interval)
    }

    pub(super) fn as_nanos(self) -> Nanos {
        Nanos(i64::try_from(self.0.saturating_mul(1_000)).unwrap_or(i64::MAX))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
/// Saturating signed nanoseconds used by pprof sample values.
pub(super) struct Nanos(pub(super) i64);

impl Nanos {
    pub(super) fn get(self) -> i64 {
        self.0
    }

    pub(super) fn is_positive(self) -> bool {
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
pub(super) struct FrameId(pub(super) u32);

impl FrameId {
    pub(super) fn index(self) -> usize {
        self.0 as usize
    }
}

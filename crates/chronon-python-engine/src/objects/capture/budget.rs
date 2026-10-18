//! Separate cumulative allowances for reads, owned storage, and occurrences.

use crate::preview::StopReason;
use chronon_process::{ProcessMemory, RemoteAddress, RemoteRead};
use std::cell::Cell;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureLimits {
    pub work: usize,
    pub storage: usize,
    pub occurrences: usize,
}

impl CaptureLimits {
    pub const ZERO: Self = Self {
        work: 0,
        storage: 0,
        occurrences: 0,
    };
    /// Provisional finite dump totals. They are cumulative admitted units, not RSS.
    pub const NORMAL_DUMP: Self = Self {
        work: 64 << 20,
        storage: 64 << 20,
        occurrences: 262_144,
    };
    pub const VERBOSE_DUMP: Self = Self {
        work: 512 << 20,
        storage: 512 << 20,
        occurrences: 2_097_152,
    };

    fn min(self, other: Self) -> Self {
        Self {
            work: self.work.min(other.work),
            storage: self.storage.min(other.storage),
            occurrences: self.occurrences.min(other.occurrences),
        }
    }

    fn subtract(self, cost: Self) -> Self {
        Self {
            work: self.work - cost.work,
            storage: self.storage - cost.storage,
            occurrences: self.occurrences - cost.occurrences,
        }
    }
}

/// Shared by every value, frame, and thread in one capture operation.
/// Storage charges are conservative and cumulative, including temporary buffers
/// and logical string payloads for each displayed occurrence. Shared payloads
/// still reserve that logical size to bound the later formatting allowance.
/// No charge is refunded when a value, frame, read, or cache entry fails.
#[derive(Debug)]
pub struct CaptureBudget {
    limits: CaptureLimits,
    // Componentwise value <= frame <= total. Scope changes preserve this order;
    // successful charges subtract the same cost from all three ledgers.
    total: Cell<CaptureLimits>,
    frame: Cell<CaptureLimits>,
    value: Cell<CaptureLimits>,
    denial: Cell<Option<StopReason>>,
}

impl CaptureBudget {
    #[must_use]
    pub const fn new(limits: CaptureLimits) -> Self {
        Self {
            limits,
            total: Cell::new(limits),
            frame: Cell::new(limits),
            value: Cell::new(limits),
            denial: Cell::new(None),
        }
    }

    pub fn begin_frame(&self, limits: CaptureLimits) {
        let remaining = self.total.get().min(limits);
        self.frame.set(remaining);
        self.value.set(remaining);
        self.denial.set(None);
    }

    pub fn end_frame(&self) {
        self.frame.set(self.total.get());
        self.value.set(self.total.get());
    }

    pub fn begin_value(&self, limits: CaptureLimits) {
        self.value.set(self.frame.get().min(limits));
        self.denial.set(None);
    }

    pub fn end_value(&self) {
        self.value.set(self.frame.get());
    }

    #[must_use]
    pub fn remaining(&self) -> CaptureLimits {
        self.value.get()
    }

    #[must_use]
    pub fn used(&self) -> CaptureLimits {
        self.limits.subtract(self.total.get())
    }

    #[must_use]
    pub fn reserve_occurrences(&self, count: usize) -> bool {
        self.charge(CaptureLimits {
            occurrences: count,
            ..CaptureLimits::ZERO
        })
        .is_ok()
    }

    #[must_use]
    pub fn reserve_storage(&self, bytes: usize) -> bool {
        bytes == 0
            || self
                .charge(CaptureLimits {
                    storage: bytes,
                    ..CaptureLimits::ZERO
                })
                .is_ok()
    }

    #[must_use]
    pub fn charge_work(&self, count: usize) -> bool {
        self.charge(CaptureLimits {
            work: count,
            ..CaptureLimits::ZERO
        })
        .is_ok()
    }

    pub(in crate::objects) fn charge(&self, cost: CaptureLimits) -> Result<(), StopReason> {
        let available = self.remaining();
        let stopped = if cost.work > available.work {
            Some(StopReason::WorkLimit)
        } else if cost.storage > available.storage {
            Some(StopReason::StorageLimit)
        } else if cost.occurrences > available.occurrences {
            Some(StopReason::OccurrenceLimit)
        } else {
            None
        };
        if let Some(reason) = stopped {
            self.denial.set(Some(reason));
            return Err(reason);
        }
        self.total.set(self.total.get().subtract(cost));
        self.frame.set(self.frame.get().subtract(cost));
        self.value.set(self.value.get().subtract(cost));
        Ok(())
    }

    #[must_use]
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.denial.get()
    }

    pub(in crate::objects) fn take_denial(&self) -> Option<StopReason> {
        self.denial.take()
    }
}

/// Admit the full replacement table before growth, including spare buckets and
/// control bytes. Temporary overlap with the old table remains charged too.
pub(in crate::objects) fn reserve_hash_entries<K: std::hash::Hash + Eq, V>(
    table: &mut rustc_hash::FxHashMap<K, V>,
    additional: usize,
    budget: &CaptureBudget,
) -> Result<(), StopReason> {
    if let Some(additional) = admit_hash_growth(
        table.len(),
        table.capacity(),
        additional,
        std::mem::size_of::<(K, V)>(),
        budget,
    )? {
        table
            .try_reserve(additional)
            .map_err(|_| StopReason::StorageLimit)?;
    }
    Ok(())
}

pub(in crate::objects) fn reserve_hash_set_entries<K: std::hash::Hash + Eq>(
    table: &mut rustc_hash::FxHashSet<K>,
    additional: usize,
    budget: &CaptureBudget,
) -> Result<(), StopReason> {
    if let Some(additional) = admit_hash_growth(
        table.len(),
        table.capacity(),
        additional,
        std::mem::size_of::<K>(),
        budget,
    )? {
        table
            .try_reserve(additional)
            .map_err(|_| StopReason::StorageLimit)?;
    }
    Ok(())
}

fn admit_hash_growth(
    len: usize,
    current: usize,
    additional: usize,
    entry_size: usize,
    budget: &CaptureBudget,
) -> Result<Option<usize>, StopReason> {
    let required = len
        .checked_add(additional)
        .ok_or(StopReason::StorageLimit)?;
    if required <= current {
        return Ok(None);
    }
    let capacity = current.saturating_mul(2).max(4).max(required);
    let bytes = capacity
        .saturating_mul(entry_size.saturating_add(16))
        .saturating_mul(2);
    if !budget.reserve_storage(bytes) {
        return Err(StopReason::StorageLimit);
    }
    Ok(Some(capacity - len))
}

/// Read attempts remain charged on failure. Owned read buffers are admitted
/// before calling a backend that can allocate them.
pub struct CaptureMemory<'a, P> {
    inner: &'a P,
    budget: &'a CaptureBudget,
}

impl<'a, P> CaptureMemory<'a, P> {
    pub const fn new(inner: &'a P, budget: &'a CaptureBudget) -> Self {
        Self { inner, budget }
    }

    fn request(&self, bytes: usize, owned: bool) -> chronon_process::Result<()> {
        self.budget
            .charge(CaptureLimits {
                work: bytes.max(1),
                storage: if owned { bytes } else { 0 },
                occurrences: 0,
            })
            .map_err(|reason| {
                chronon_process::Error::InvalidData(format!("local capture stopped: {reason:?}"))
            })
    }
}

impl<P: ProcessMemory> ProcessMemory for CaptureMemory<'_, P> {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> chronon_process::Result<()> {
        self.request(buf.len(), false)?;
        self.inner.read(addr, buf)
    }

    fn read_memory(&self, addr: RemoteAddress, len: usize) -> chronon_process::Result<Vec<u8>> {
        self.request(len, true)?;
        self.inner.read_memory(addr, len)
    }

    fn read_partial(&self, addr: RemoteAddress, buf: &mut [u8]) -> chronon_process::Result<usize> {
        self.request(buf.len(), false)?;
        self.inner.read_partial(addr, buf)
    }

    fn read_vectored(&self, reads: &mut [RemoteRead<'_>]) -> chronon_process::Result<()> {
        let bytes = reads
            .iter()
            .try_fold(0usize, |sum, read| sum.checked_add(read.len().max(1)))
            .ok_or_else(|| {
                chronon_process::Error::InvalidData("capture read work overflow".into())
            })?;
        self.request(bytes, false)?;
        self.inner.read_vectored(reads)
    }

    fn write(&self, _: RemoteAddress, _: &[u8]) -> chronon_process::Result<()> {
        Err(chronon_process::Error::InvalidData(
            "capture memory is read-only".into(),
        ))
    }

    fn pid(&self) -> chronon_process::Pid {
        self.inner.pid()
    }

    fn attach_options(&self) -> Option<chronon_process::ProcessAttachOptions> {
        self.inner.attach_options()
    }

    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t {
        self.inner.task()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbitrary_scope_traces_match_three_ledger_reference() {
        fn limits([work, storage, occurrences]: [usize; 3]) -> CaptureLimits {
            CaptureLimits {
                work,
                storage,
                occurrences,
            }
        }

        fn lanes(value: CaptureLimits) -> [usize; 3] {
            [value.work, value.storage, value.occurrences]
        }

        let samples = [
            [0; 3],
            [usize::MAX; 3],
            [usize::MAX, 0, 1],
            [1, usize::MAX, 0],
            [0, 1, usize::MAX],
            [2, 3, 5],
            [5, 2, 3],
        ];
        let reasons = [
            StopReason::WorkLimit,
            StopReason::StorageLimit,
            StopReason::OccurrenceLimit,
        ];
        for initial in samples {
            for seed in 0..8 {
                let budget = CaptureBudget::new(limits(initial));
                let (mut total, mut frame, mut value) = (initial, initial, initial);
                let mut denial = None;
                let mut random = seed as u64;
                for _ in 0..64 {
                    random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let request = samples[((random >> 32) as usize) % samples.len()];
                    let operation = (random >> 48) % 9;
                    match operation {
                        0 => {
                            frame = std::array::from_fn(|i| total[i].min(request[i]));
                            value = frame;
                            denial = None;
                            budget.begin_frame(limits(request));
                        }
                        1 => {
                            frame = total;
                            value = total;
                            budget.end_frame();
                        }
                        2 => {
                            value = std::array::from_fn(|i| total[i].min(frame[i]).min(request[i]));
                            denial = None;
                            budget.begin_value(limits(request));
                        }
                        3 => {
                            value = std::array::from_fn(|i| total[i].min(frame[i]));
                            budget.end_value();
                        }
                        4..=7 => {
                            let cost = match operation {
                                5 => [0, request[1], 0],
                                6 => [request[0], 0, 0],
                                7 => [0, 0, request[2]],
                                _ => request,
                            };
                            let failure = (0..3)
                                .find(|&i| cost[i] > total[i].min(frame[i]).min(value[i]))
                                .map(|i| reasons[i]);
                            if let Some(reason) = failure {
                                denial = Some(reason);
                            } else {
                                for i in 0..3 {
                                    total[i] -= cost[i];
                                    frame[i] -= cost[i];
                                    value[i] -= cost[i];
                                }
                            }
                            match operation {
                                5 => assert_eq!(budget.reserve_storage(cost[1]), failure.is_none()),
                                6 => assert_eq!(budget.charge_work(cost[0]), failure.is_none()),
                                7 => assert_eq!(
                                    budget.reserve_occurrences(cost[2]),
                                    failure.is_none()
                                ),
                                _ => assert_eq!(
                                    budget.charge(limits(cost)),
                                    failure.map_or(Ok(()), Err)
                                ),
                            }
                        }
                        _ => assert_eq!(budget.take_denial(), denial.take()),
                    }
                    assert_eq!(lanes(budget.total.get()), total);
                    assert_eq!(lanes(budget.frame.get()), frame);
                    assert_eq!(lanes(budget.value.get()), value);
                    assert_eq!(
                        lanes(budget.remaining()),
                        std::array::from_fn(|i| total[i].min(frame[i]).min(value[i]))
                    );
                    assert_eq!(
                        lanes(budget.used()),
                        std::array::from_fn(|i| initial[i] - total[i])
                    );
                    assert_eq!(budget.stop_reason(), denial);
                }
            }
        }
    }

    #[test]
    fn zero_storage_keeps_prior_denial_and_failed_charges_are_atomic() {
        for (work, storage, occurrences, reason) in [
            (2, 2, 2, StopReason::WorkLimit),
            (0, 2, 2, StopReason::StorageLimit),
            (0, 0, 2, StopReason::OccurrenceLimit),
        ] {
            let budget = CaptureBudget::new(CaptureLimits {
                work: 1,
                storage: 1,
                occurrences: 1,
            });
            assert_eq!(
                budget.charge(CaptureLimits {
                    work,
                    storage,
                    occurrences,
                }),
                Err(reason)
            );
            assert!(budget.reserve_storage(0));
            assert_eq!(budget.used(), CaptureLimits::ZERO);
            assert_eq!(budget.stop_reason(), Some(reason));
            assert!(budget.charge_work(1));
            assert_eq!(budget.stop_reason(), Some(reason));
            assert_eq!(budget.take_denial(), Some(reason));
            assert_eq!(budget.stop_reason(), None);
        }
    }

    #[test]
    fn nested_scopes_cannot_reset_capture_totals() {
        let limits = CaptureLimits {
            work: 12,
            storage: 10,
            occurrences: 5,
        };
        let budget = CaptureBudget::new(limits);
        budget.begin_frame(limits);
        budget.begin_value(limits);
        assert!(budget.charge_work(8));
        assert!(budget.reserve_storage(7));
        assert!(budget.reserve_occurrences(3));
        budget.end_value();
        budget.begin_frame(limits);
        budget.begin_value(limits);
        assert_eq!(
            budget.remaining(),
            CaptureLimits {
                work: 4,
                storage: 3,
                occurrences: 2
            }
        );
        assert!(!budget.reserve_occurrences(3));
        assert_eq!(budget.used().occurrences, 3);
        assert!(budget.reserve_occurrences(2));
        assert!(!budget.reserve_occurrences(1));
    }
}

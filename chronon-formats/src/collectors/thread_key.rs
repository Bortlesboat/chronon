/// Process-scoped thread identity used as a collector map key.
///
/// The packed representation is `[process_id:u32 | thread_id:u64]`. Converting
/// the process id through `u32` prevents negative ids from sign-extending into
/// the unused high bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct ThreadKey(pub(super) u128);

impl ThreadKey {
    pub(super) fn from_profile_ids(
        thread_id: chronon_process::NativeThreadId,
        process_id: crate::collectors::binary_format::ProfileProcessId,
    ) -> Self {
        Self::from_wire(process_id.as_u32(), thread_id.as_u64())
    }

    /// Combine a process id and its native thread id.
    #[inline]
    #[must_use]
    pub(super) fn new(process_id: i32, thread_id: u64) -> Self {
        Self::from_wire(process_id as u32, thread_id)
    }

    #[inline]
    #[must_use]
    pub(super) fn from_wire(process_id: u32, thread_id: u64) -> Self {
        Self((u128::from(process_id) << 64) | u128::from(thread_id))
    }

    #[inline]
    #[must_use]
    pub(super) fn process_id(self) -> u32 {
        (self.0 >> 64) as u32
    }

    /// Return the native thread id stored in this key.
    #[inline]
    #[must_use]
    pub(super) fn tid(self) -> u64 {
        self.0 as u64
    }

    /// Return whether the thread id matches its process id.
    #[inline]
    #[must_use]
    pub(super) fn is_main_thread(self) -> bool {
        self.tid() == u64::from(self.process_id())
    }
}

impl std::fmt::Display for ThreadKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

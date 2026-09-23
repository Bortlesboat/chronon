//! Shared module image-base representation.

/// The image-wide base addresses for one loaded object.
///
/// `avma` is the runtime address that corresponds to the object's `svma`.
/// Every mapping of the same loaded image shares this pair when correlation
/// against the object file succeeds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ModuleImageBase {
    pub(crate) avma: u64,
    pub(crate) svma: u64,
}

impl ModuleImageBase {
    #[must_use]
    pub(crate) const fn new(avma: u64, svma: u64) -> Self {
        Self { avma, svma }
    }

    #[must_use]
    pub(crate) fn relative_address(self, avma: u64) -> Option<u64> {
        avma.checked_sub(self.avma)
    }

    #[must_use]
    #[cfg(target_os = "linux")]
    pub(crate) fn svma_for_avma(self, avma: u64) -> Option<u64> {
        self.relative_address(avma)?.checked_add(self.svma)
    }
}

#[cfg(test)]
mod tests {
    use super::ModuleImageBase;

    #[test]
    fn address_translation_rejects_underflow_and_overflow() {
        let base = ModuleImageBase::new(0x2000, 0x1000);
        assert_eq!(base.relative_address(0x2800), Some(0x800));
        #[cfg(target_os = "linux")]
        assert_eq!(base.svma_for_avma(0x2800), Some(0x1800));
        assert_eq!(base.relative_address(0x1fff), None);

        #[cfg(target_os = "linux")]
        {
            let overflowing = ModuleImageBase::new(0, u64::MAX);
            assert_eq!(overflowing.svma_for_avma(1), None);
        }
    }
}

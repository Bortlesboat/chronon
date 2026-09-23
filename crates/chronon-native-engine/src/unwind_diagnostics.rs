/// Reason native unwinding used a frame pointer instead of module unwind data.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
#[repr(u8)]
pub enum NativeUnwindFallbackKind {
    /// The instruction address did not belong to a loaded module.
    NoModule = 0,
    /// The module had no usable unwind data.
    NoModuleUnwindData = 1,
    /// The `.eh_frame_hdr` lookup did not cover the address.
    EhFrameHdrLookup = 2,
    /// The fallback DWARF CFI index did not cover the address.
    DwarfCfiIndexLookup = 3,
    /// Reading an FDE from its recorded offset failed.
    DwarfFdeRead = 4,
    /// Computing unwind information for the address failed.
    DwarfUnwindInfo = 5,
    /// The DWARF rule moved the stack pointer backwards.
    DwarfStackPointerMovedBackwards = 6,
    /// The DWARF rule did not advance to another frame.
    DwarfDidNotAdvance = 7,
    /// The DWARF rule could not recover the canonical frame address.
    DwarfCouldNotRecoverCfa = 8,
    /// The DWARF rule could not recover the return address.
    DwarfCouldNotRecoverReturnAddress = 9,
    /// The DWARF rule could not recover the frame pointer.
    DwarfCouldNotRecoverFramePointer = 10,
    /// Compact unwind information could not produce a rule.
    CompactUnwindInfo = 11,
    /// Compact unwind information referred to unavailable DWARF data.
    NoDwarfData = 12,
    /// PE unwind information could not produce a rule.
    PeUnwindInfo = 13,
}

impl NativeUnwindFallbackKind {
    /// All fallback reasons in counter order.
    pub const ALL: [Self; 14] = [
        Self::NoModule,
        Self::NoModuleUnwindData,
        Self::EhFrameHdrLookup,
        Self::DwarfCfiIndexLookup,
        Self::DwarfFdeRead,
        Self::DwarfUnwindInfo,
        Self::DwarfStackPointerMovedBackwards,
        Self::DwarfDidNotAdvance,
        Self::DwarfCouldNotRecoverCfa,
        Self::DwarfCouldNotRecoverReturnAddress,
        Self::DwarfCouldNotRecoverFramePointer,
        Self::CompactUnwindInfo,
        Self::NoDwarfData,
        Self::PeUnwindInfo,
    ];

    /// Stable key used in machine-readable statistics.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::NoModule => "no_module",
            Self::NoModuleUnwindData => "no_module_unwind_data",
            Self::EhFrameHdrLookup => "eh_frame_hdr_lookup",
            Self::DwarfCfiIndexLookup => "dwarf_cfi_index_lookup",
            Self::DwarfFdeRead => "dwarf_fde_read",
            Self::DwarfUnwindInfo => "dwarf_unwind_info",
            Self::DwarfStackPointerMovedBackwards => "dwarf_stack_pointer_moved_backwards",
            Self::DwarfDidNotAdvance => "dwarf_did_not_advance",
            Self::DwarfCouldNotRecoverCfa => "dwarf_could_not_recover_cfa",
            Self::DwarfCouldNotRecoverReturnAddress => "dwarf_could_not_recover_return_address",
            Self::DwarfCouldNotRecoverFramePointer => "dwarf_could_not_recover_frame_pointer",
            Self::CompactUnwindInfo => "compact_unwind_info",
            Self::NoDwarfData => "no_dwarf_data",
            Self::PeUnwindInfo => "pe_unwind_info",
        }
    }
}

const _: () = {
    let mut index = 0;
    while index < NativeUnwindFallbackKind::ALL.len() {
        assert!(NativeUnwindFallbackKind::ALL[index] as usize == index);
        index += 1;
    }
};

//! Canonical debug offsets normalized across supported Python versions.
//!
//! This is the "target" format that all version-specific structs are converted to.

use std::num::NonZeroUsize;

use chronon_process::StructOffset;

pub(crate) const PY_TAG_BITS: usize = 0b11;

/// CPython `PY_VERSION_HEX` as exported by the debug-offset table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PyVersion(u64);

impl PyVersion {
    #[must_use]
    pub(crate) const fn from_hex(hex: u64) -> Self {
        Self(hex)
    }

    /// Pack a version with just major/minor, as test fixtures need.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new(major: u8, minor: u8) -> Self {
        Self(((major as u64) << 24) | ((minor as u64) << 16))
    }

    #[cfg(all(test, target_os = "linux"))]
    #[must_use]
    pub(crate) const fn hex(self) -> u64 {
        self.0
    }

    #[must_use]
    pub(crate) const fn major(self) -> u32 {
        ((self.0 >> 24) & 0xFF) as u32
    }

    #[must_use]
    pub(crate) const fn minor(self) -> u32 {
        ((self.0 >> 16) & 0xFF) as u32
    }

    #[must_use]
    pub(crate) const fn micro(self) -> u32 {
        ((self.0 >> 8) & 0xFF) as u32
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
/// Nonzero byte size reported for a remote CPython structure.
pub struct RemoteStructSize(NonZeroUsize);

impl RemoteStructSize {
    pub(crate) fn from_wire(value: u64) -> Option<Self> {
        usize::try_from(value)
            .ok()
            .and_then(NonZeroUsize::new)
            .map(Self)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn try_new(value: usize) -> Option<Self> {
        match NonZeroUsize::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    #[must_use]
    pub const fn new(value: NonZeroUsize) -> Self {
        Self(value)
    }

    #[must_use]
    pub(crate) const fn as_usize(self) -> usize {
        self.0.get()
    }
}

macro_rules! canonical_offsets {
    ($(#[$meta:meta])* $name:ident { size $(, $field:ident)* $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy)]
        pub(crate) struct $name {
            pub(crate) size: RemoteStructSize,
            $(pub(crate) $field: StructOffset,)*
        }
    };
    ($(#[$meta:meta])* $name:ident { $($field:ident),* $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy)]
        pub(crate) struct $name {
            $(pub(crate) $field: StructOffset,)*
        }
    };
}

#[derive(Debug, Clone, Copy)]
/// Offsets used to find the interpreter list in `_PyRuntimeState`.
pub struct RuntimeStateOffsets {
    pub interpreters_head: StructOffset,
}

canonical_offsets!(ErrStackItemOffsets { exc_value });
canonical_offsets!(PyObjectOffsets { size, ob_type });
canonical_offsets!(TupleObjectOffsets {
    size,
    ob_item,
    ob_size
});
canonical_offsets!(ListObjectOffsets {
    size,
    ob_item,
    ob_size
});
canonical_offsets!(SetObjectOffsets {
    size,
    used,
    table,
    mask
});
canonical_offsets!(DictObjectOffsets {
    size,
    ma_keys,
    ma_values
});
canonical_offsets!(FloatObjectOffsets { size, ob_fval });
canonical_offsets!(LongObjectOffsets {
    size,
    lv_tag,
    ob_digit
});
canonical_offsets!(BytesObjectOffsets {
    size,
    ob_size,
    ob_sval
});
canonical_offsets!(UnicodeObjectOffsets {
    size,
    state,
    length,
    asciiobject_size
});
canonical_offsets!(GenObjectOffsets { size });

#[derive(Debug, Clone, Copy)]
/// Offsets used to read one `PyInterpreterState`.
pub struct InterpreterStateOffsets {
    pub(crate) size: RemoteStructSize,
    pub(crate) id: StructOffset,
    pub(crate) next: StructOffset,
    pub(crate) threads_head: StructOffset,
    /// Offset of the main thread-state pointer, when CPython exports it.
    pub threads_main: Option<StructOffset>,
    pub(crate) gc: StructOffset,
    pub(crate) ceval_gil: StructOffset,
    pub(crate) gil_runtime_state: StructOffset,
    pub(crate) gil_runtime_state_locked: StructOffset,
    pub(crate) gil_runtime_state_holder: StructOffset,
    pub(crate) code_object_generation: Option<StructOffset>,
    pub(crate) tlbc_generation: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
/// Offsets used to read one `PyThreadState`.
pub struct ThreadStateOffsets {
    /// Number of bytes required for the available fields.
    pub size: RemoteStructSize,
    pub(crate) next: StructOffset,
    pub(crate) interp: StructOffset,
    pub current_frame: StructOffset,
    pub(crate) base_frame: Option<StructOffset>,
    /// Offset of the last frame used by nonblocking sampling, when available.
    pub last_profiled_frame: Option<StructOffset>,
    /// Offset of the sequence paired with `last_profiled_frame`, when available.
    pub last_profiled_frame_seq: Option<StructOffset>,
    pub(crate) thread_id: StructOffset,
    pub(crate) native_thread_id: StructOffset,
    pub datastack_chunk: StructOffset,
    pub(crate) status: Option<StructOffset>,
    /// Offset of the GIL ownership flag, when available.
    pub holds_gil: Option<StructOffset>,
    pub(crate) gil_requested: Option<StructOffset>,
    pub(crate) gc_frame: Option<StructOffset>,
    pub(crate) current_exception: Option<StructOffset>,
    pub(crate) exc_state: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct InterpreterFrameOffsets {
    pub(crate) size: RemoteStructSize,
    pub(crate) previous: StructOffset,
    pub(crate) executable: StructOffset,
    pub(crate) instr_ptr: StructOffset,
    pub(crate) localsplus: StructOffset,
    pub(crate) owner: StructOffset,
    pub(crate) stackpointer: Option<StructOffset>,
    pub(crate) tlbc_index: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CodeObjectOffsets {
    pub(crate) size: RemoteStructSize,
    pub(crate) filename: StructOffset,
    pub(crate) qualname: StructOffset,
    pub(crate) linetable: StructOffset,
    pub(crate) firstlineno: StructOffset,
    pub(crate) argcount: StructOffset,
    pub(crate) localsplusnames: StructOffset,
    pub(crate) localspluskinds: StructOffset,
    pub(crate) co_code_adaptive: StructOffset,
    pub(crate) co_tlbc: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct GCOffsets {
    pub(crate) size: RemoteStructSize,
    pub(crate) collecting: StructOffset,
    pub(crate) frame: Option<StructOffset>,
}

/// Internal normalized type offsets. Older wire layouts omit the tail fields.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CanonicalTypeObjectOffsets {
    pub(crate) size: RemoteStructSize,
    pub(crate) tp_name: StructOffset,
    pub(crate) tp_flags: StructOffset,
    pub(crate) tp_basicsize: Option<StructOffset>,
    pub(crate) tp_dictoffset: Option<StructOffset>,
}

/// Internal normalized heap-type offsets.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CanonicalHeapTypeObjectOffsets {
    pub(crate) ht_cached_keys: StructOffset,
}

/// Debug offsets normalized across wire versions.
///
/// Version-dependent fields and field groups are `None` when the source wire
/// layout does not provide them.
#[derive(Debug, Clone, Copy)]
pub struct PyDebugOffsets {
    /// Cookie that identifies the CPython debug-offset table.
    pub cookie: [u8; 8],
    pub(crate) version: PyVersion,
    pub(crate) free_threaded: bool,
    pub runtime_state: RuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets,
    pub thread_state: ThreadStateOffsets,
    pub(crate) err_stackitem: Option<ErrStackItemOffsets>,
    pub(crate) interpreter_frame: InterpreterFrameOffsets,
    pub(crate) code_object: CodeObjectOffsets,
    pub(crate) pyobject: PyObjectOffsets,
    pub(crate) type_object: CanonicalTypeObjectOffsets,
    pub(crate) heap_type_object: Option<CanonicalHeapTypeObjectOffsets>,
    pub(crate) tuple_object: TupleObjectOffsets,
    pub(crate) list_object: ListObjectOffsets,
    pub(crate) set_object: Option<SetObjectOffsets>,
    pub(crate) dict_object: DictObjectOffsets,
    pub(crate) float_object: FloatObjectOffsets,
    pub(crate) long_object: LongObjectOffsets,
    pub(crate) bytes_object: BytesObjectOffsets,
    pub(crate) unicode_object: UnicodeObjectOffsets,
    pub(crate) gc: GCOffsets,
    pub(crate) gen_object: Option<GenObjectOffsets>,
}

impl PyDebugOffsets {
    #[must_use]
    pub fn major_version(&self) -> u32 {
        self.version.major()
    }

    #[must_use]
    pub fn minor_version(&self) -> u32 {
        self.version.minor()
    }

    #[must_use]
    pub fn micro_version(&self) -> u32 {
        self.version.micro()
    }

    /// Get human-readable version string
    #[must_use]
    pub fn version_string(&self) -> String {
        format!(
            "{}.{}.{}",
            self.major_version(),
            self.minor_version(),
            self.micro_version()
        )
    }

    /// Check if exception detection is available (`current_exception` offset exists).
    /// Python 3.12 is excluded because its exception fields have different semantics
    /// (`exc_state.exc_value` contains None instead of NULL when no exception).
    #[must_use]
    pub fn supports_exception_detection(&self) -> bool {
        self.thread_state.current_exception.is_some() && self.minor_version() != 12
    }

    /// Check if `exc_state.exc_value` can be used for exception detection.
    /// Python 3.12 is excluded because it sets `exc_state.exc_value` to None (not NULL)
    /// when no exception, which would cause false positives.
    #[must_use]
    pub fn supports_exc_state_detection(&self) -> bool {
        self.thread_state.exc_state.is_some()
            && self.err_stackitem.is_some()
            && self.minor_version() != 12
    }
}

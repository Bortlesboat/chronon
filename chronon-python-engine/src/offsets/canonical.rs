//! Canonical debug offsets normalized across supported Python versions.
//!
//! This is the "target" format that all version-specific structs are converted to.

use std::num::NonZeroUsize;

use chronon_process::StructOffset;

use super::common::PY_DEBUG_COOKIE;

pub const PY_TAG_BITS: usize = 0b11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteStructSize(NonZeroUsize);

impl RemoteStructSize {
    pub(crate) fn from_wire(value: u64) -> Option<Self> {
        usize::try_from(value)
            .ok()
            .and_then(NonZeroUsize::new)
            .map(Self)
    }

    #[must_use]
    pub const fn try_new(value: usize) -> Option<Self> {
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
    pub const fn as_usize(self) -> usize {
        self.0.get()
    }
}

macro_rules! canonical_offsets {
    ($name:ident { size, $($field:ident),* $(,)? }) => {
        #[derive(Debug, Clone, Copy)]
        pub struct $name {
            pub size: RemoteStructSize,
            $(pub $field: StructOffset,)*
        }
    };
    ($name:ident { $($field:ident),* $(,)? }) => {
        #[derive(Debug, Clone, Copy)]
        pub struct $name {
            $(pub $field: StructOffset,)*
        }
    };
}

canonical_offsets!(RuntimeStateOffsets {
    size,
    finalizing,
    interpreters_head
});
canonical_offsets!(ErrStackItemOffsets { exc_value });
canonical_offsets!(PyObjectOffsets { size, ob_type });
canonical_offsets!(TypeObjectOffsets {
    size,
    tp_name,
    tp_repr,
    tp_flags
});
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
canonical_offsets!(GenObjectOffsets {
    size,
    gi_name,
    gi_iframe,
    gi_frame_state
});
canonical_offsets!(LlistNodeOffsets { next, prev });
canonical_offsets!(DebuggerSupportOffsets {
    eval_breaker,
    remote_debugger_support,
    remote_debugging_enabled,
    debugger_pending_call,
    debugger_script_path,
    debugger_script_path_size,
});

#[derive(Debug, Clone, Copy)]
pub struct InterpreterStateOffsets {
    pub size: RemoteStructSize,
    pub id: StructOffset,
    pub next: StructOffset,
    pub threads_head: StructOffset,
    pub threads_main: Option<StructOffset>,
    pub gc: StructOffset,
    pub imports_modules: Option<StructOffset>,
    pub sysdict: StructOffset,
    pub builtins: StructOffset,
    pub ceval_gil: StructOffset,
    pub gil_runtime_state: StructOffset,
    pub gil_runtime_state_enabled: Option<StructOffset>,
    pub gil_runtime_state_locked: StructOffset,
    pub gil_runtime_state_holder: StructOffset,
    pub code_object_generation: Option<StructOffset>,
    pub tlbc_generation: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
pub struct ThreadStateOffsets {
    pub size: RemoteStructSize,
    pub prev: StructOffset,
    pub next: StructOffset,
    pub interp: StructOffset,
    pub current_frame: StructOffset,
    pub base_frame: Option<StructOffset>,
    pub last_profiled_frame: Option<StructOffset>,
    pub last_profiled_frame_seq: Option<StructOffset>,
    pub thread_id: StructOffset,
    pub native_thread_id: StructOffset,
    pub datastack_chunk: StructOffset,
    pub status: Option<StructOffset>,
    pub holds_gil: Option<StructOffset>,
    pub gil_requested: Option<StructOffset>,
    pub gc_frame: Option<StructOffset>,
    pub current_exception: Option<StructOffset>,
    pub exc_state: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
pub struct InterpreterFrameOffsets {
    pub size: RemoteStructSize,
    pub previous: StructOffset,
    pub executable: StructOffset,
    pub instr_ptr: StructOffset,
    pub localsplus: StructOffset,
    pub owner: StructOffset,
    pub stackpointer: Option<StructOffset>,
    pub tlbc_index: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
pub struct CodeObjectOffsets {
    pub size: RemoteStructSize,
    pub filename: StructOffset,
    pub name: StructOffset,
    pub qualname: StructOffset,
    pub linetable: StructOffset,
    pub firstlineno: StructOffset,
    pub argcount: StructOffset,
    pub localsplusnames: StructOffset,
    pub localspluskinds: StructOffset,
    pub co_code_adaptive: StructOffset,
    pub co_tlbc: Option<StructOffset>,
}

#[derive(Debug, Clone, Copy)]
pub struct GCOffsets {
    pub size: RemoteStructSize,
    pub collecting: StructOffset,
    pub frame: Option<StructOffset>,
    pub generation_stats_size: Option<StructOffset>,
    pub generation_stats: Option<StructOffset>,
}

/// Internal normalized type offsets. Older wire layouts omit the tail fields.
#[derive(Debug, Clone, Copy)]
pub struct CanonicalTypeObjectOffsets {
    pub size: RemoteStructSize,
    pub tp_name: StructOffset,
    pub tp_repr: StructOffset,
    pub tp_flags: StructOffset,
    pub tp_basicsize: Option<StructOffset>,
    pub tp_dictoffset: Option<StructOffset>,
}

impl From<TypeObjectOffsets> for CanonicalTypeObjectOffsets {
    fn from(offsets: TypeObjectOffsets) -> Self {
        Self {
            size: offsets.size,
            tp_name: offsets.tp_name,
            tp_repr: offsets.tp_repr,
            tp_flags: offsets.tp_flags,
            tp_basicsize: None,
            tp_dictoffset: None,
        }
    }
}

/// Internal normalized heap-type offsets.
#[derive(Debug, Clone, Copy)]
pub struct CanonicalHeapTypeObjectOffsets {
    pub size: RemoteStructSize,
    pub ht_cached_keys: StructOffset,
}

/// Debug offsets normalized across wire versions.
///
/// Version-dependent fields and field groups are `None` when the source wire
/// layout does not provide them.
#[derive(Debug, Clone, Copy)]
pub struct PyDebugOffsets {
    pub cookie: [u8; 8],
    pub version: u64,
    pub free_threaded: u64,
    pub runtime_state: RuntimeStateOffsets,
    pub interpreter_state: InterpreterStateOffsets,
    pub thread_state: ThreadStateOffsets,
    pub err_stackitem: Option<ErrStackItemOffsets>,
    pub interpreter_frame: InterpreterFrameOffsets,
    pub code_object: CodeObjectOffsets,
    pub pyobject: PyObjectOffsets,
    pub type_object: CanonicalTypeObjectOffsets,
    pub heap_type_object: Option<CanonicalHeapTypeObjectOffsets>,
    pub tuple_object: TupleObjectOffsets,
    pub list_object: ListObjectOffsets,
    pub set_object: Option<SetObjectOffsets>,
    pub dict_object: DictObjectOffsets,
    pub float_object: FloatObjectOffsets,
    pub long_object: LongObjectOffsets,
    pub bytes_object: BytesObjectOffsets,
    pub unicode_object: UnicodeObjectOffsets,
    pub gc: GCOffsets,
    pub gen_object: Option<GenObjectOffsets>,
    pub llist_node: Option<LlistNodeOffsets>,
    pub debugger_support: Option<DebuggerSupportOffsets>,
}

impl PyDebugOffsets {
    #[must_use]
    pub fn validate_cookie(&self) -> bool {
        self.cookie == *PY_DEBUG_COOKIE
    }

    #[must_use]
    pub fn major_version(&self) -> u32 {
        ((self.version >> 24) & 0xFF) as u32
    }

    #[must_use]
    pub fn minor_version(&self) -> u32 {
        ((self.version >> 16) & 0xFF) as u32
    }

    #[must_use]
    pub fn micro_version(&self) -> u32 {
        ((self.version >> 8) & 0xFF) as u32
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

    /// Check if GIL detection is available (`holds_gil` offset exists)
    #[must_use]
    pub fn supports_gil_detection(&self) -> bool {
        self.thread_state.holds_gil.is_some()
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

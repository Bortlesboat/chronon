use std::num::NonZeroUsize;

#[derive(Debug, Clone, Copy, PartialEq)]
/// Native unwind and symbolization limits for one capture path.
pub struct NativeConfig {
    /// Amount of symbol data to load.
    pub symbolization_mode: NativeSymbolizationMode,
    /// Include inlined calls when debug data provides them.
    pub inline_frames: bool,
    /// Hard limit on native frames in one stack.
    pub max_frames: NonZeroUsize,
    /// Drop Python runtime activations before symbolization. Hybrid merging
    /// substitutes mapped activations first.
    pub hide_python_runtime: bool,
}

impl Default for NativeConfig {
    fn default() -> Self {
        Self {
            symbolization_mode: NativeSymbolizationMode::Full,
            inline_frames: true,
            max_frames: match NonZeroUsize::new(1024) {
                Some(value) => value,
                None => NonZeroUsize::MIN,
            },
            hide_python_runtime: false,
        }
    }
}

/// Amount of native symbol detail requested by the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NativeSymbolizationMode {
    /// On Linux, resolve exported function names from the ELF `.dynsym` table
    /// without loading `.symtab` or DWARF. Other platforms use their minimal
    /// function-symbol lookup.
    Dynsym,
    /// Resolve function names without loading DWARF.
    Functions,
    /// Load all available debug information, including source lines and inlines.
    #[default]
    Full,
}

impl NativeSymbolizationMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dynsym => "dynsym",
            Self::Functions => "functions",
            Self::Full => "full",
        }
    }
}

impl std::str::FromStr for NativeSymbolizationMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "dynsym" => Ok(Self::Dynsym),
            "functions" => Ok(Self::Functions),
            "full" => Ok(Self::Full),
            _ => Err("expected dynsym, functions, or full".to_owned()),
        }
    }
}

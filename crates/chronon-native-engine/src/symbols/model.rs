//! Loaded-module identity and address indexing.

use super::*;
#[cfg(target_os = "linux")]
use crate::linux::MappingBacking;

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum CapturedBuildId {
    #[default]
    Uncaptured,
    Missing,
    Present {
        bytes: Arc<[u8]>,
        little_endian: bool,
    },
}

/// Module information for symbolization.
///
/// Each `SymModule` represents a single memory mapping with a mapping-specific
/// `avma_range` and an optional resolved image base.
/// Symbolization computes the address form required by the active backend from
/// that shared image base (`SVMA` on Linux, `Relative` on macOS). Unresolved
/// mappings are skipped.
#[derive(Clone)]
pub struct SymModule {
    pub(super) path: PathBuf,
    pub(super) avma_range: Range<u64>,
    pub(super) image_base: Option<ModuleImageBase>,
    /// Whether this mapping has executable permissions.
    /// Non-executable mappings (data sections) should not be symbolized.
    pub(super) is_executable: bool,
    #[cfg(target_os = "linux")]
    pub(super) backing: MappingBacking,
    #[cfg(target_os = "linux")]
    pub(super) file_identity: Option<stackpulse_jit::FileIdentity>,
    #[cfg(target_os = "linux")]
    pub(super) captured_build_id: CapturedBuildId,
    #[cfg(target_os = "linux")]
    pub(super) captured_memory_symbols: Option<Arc<crate::linux::elf_loader::MemFuncSyms>>,
    /// Whether this module is the Python runtime binary/shared library.
    pub(super) is_python_runtime: bool,
}

impl SymModule {
    /// Define one half-open mapping and its optional image-wide base.
    ///
    /// `image_base` is `(AVMA, SVMA)`. Symbol lookup is skipped while it is
    /// absent.
    #[must_use]
    pub fn new(
        path: PathBuf,
        avma_range: Range<u64>,
        image_base: Option<(u64, u64)>,
        is_executable: bool,
        is_python_runtime: bool,
    ) -> Self {
        Self {
            path,
            avma_range,
            image_base: image_base.map(|(avma, svma)| ModuleImageBase::new(avma, svma)),
            is_executable,
            #[cfg(target_os = "linux")]
            backing: MappingBacking::Linked,
            #[cfg(target_os = "linux")]
            file_identity: None,
            #[cfg(target_os = "linux")]
            captured_build_id: CapturedBuildId::Uncaptured,
            #[cfg(target_os = "linux")]
            captured_memory_symbols: None,
            is_python_runtime,
        }
    }
}

#[cfg(target_os = "linux")]
impl From<&LinuxModuleInfo> for SymModule {
    fn from(module: &LinuxModuleInfo) -> Self {
        Self {
            path: module.path.clone(),
            avma_range: module.avma_range.clone(),
            image_base: module.image_base,
            is_executable: module.is_executable,
            backing: module.backing,
            file_identity: module.file_identity,
            captured_build_id: CapturedBuildId::Uncaptured,
            captured_memory_symbols: None,
            is_python_runtime: module.is_python,
        }
    }
}

#[cfg(target_os = "linux")]
impl SymModule {
    /// Capture image identity while the mapping belongs to this snapshot.
    #[must_use]
    pub(crate) fn from_live_module(
        module: &LinuxModuleInfo,
        process: &chronon_process::LinuxProcess,
        previous: Option<&Self>,
    ) -> Self {
        let mut result = Self::from(module);
        if let Some(previous) = previous.filter(|previous| {
            previous.path == module.path
                && previous.image_base == module.image_base
                && previous.file_identity == module.file_identity
        }) {
            result.captured_build_id = previous.captured_build_id.clone();
            result.captured_memory_symbols = previous.captured_memory_symbols.clone();
            return result;
        }
        result.captured_build_id = module
            .image_base
            .and_then(|base| {
                crate::linux::elf_loader::load_build_id_from_memory(
                    process,
                    super::linux_backend::recovery_header_avma(base),
                )
                .ok()
            })
            .map_or(CapturedBuildId::Missing, |build_id| {
                CapturedBuildId::Present {
                    bytes: build_id.bytes.into(),
                    little_endian: build_id.little_endian,
                }
            });
        result
    }

    pub(crate) fn needs_memory_symbol_capture(&self) -> bool {
        self.image_base.is_some()
            && matches!(self.captured_build_id, CapturedBuildId::Missing)
            && self.captured_memory_symbols.is_none()
    }

    pub(crate) fn set_captured_memory_symbols(
        &mut self,
        symbols: crate::linux::elf_loader::MemFuncSyms,
    ) {
        self.captured_memory_symbols = Some(Arc::new(symbols));
    }
}

#[cfg(target_os = "macos")]
impl From<&MacOSModuleInfo> for SymModule {
    fn from(module: &MacOSModuleInfo) -> Self {
        Self {
            path: module.path.clone(),
            avma_range: module.avma_range.clone(),
            image_base: Some(ModuleImageBase::new(module.base_avma, module.base_svma())),
            is_executable: true,
            is_python_runtime: module.is_python,
        }
    }
}

#[derive(PartialEq)]
/// Fields that decide whether cached state for one image is still valid.
pub(super) struct MappingLayout {
    avma_range: Range<u64>,
    image_base: Option<ModuleImageBase>,
    is_executable: bool,
    #[cfg(target_os = "linux")]
    backing: MappingBacking,
    #[cfg(target_os = "linux")]
    file_identity: Option<stackpulse_jit::FileIdentity>,
    #[cfg(target_os = "linux")]
    captured_build_id: CapturedBuildId,
    #[cfg(target_os = "linux")]
    has_captured_memory_symbols: bool,
    is_python_runtime: bool,
}

impl From<&SymModule> for MappingLayout {
    fn from(module: &SymModule) -> Self {
        Self {
            avma_range: module.avma_range.clone(),
            image_base: module.image_base,
            is_executable: module.is_executable,
            #[cfg(target_os = "linux")]
            backing: module.backing,
            #[cfg(target_os = "linux")]
            file_identity: module.file_identity,
            #[cfg(target_os = "linux")]
            captured_build_id: module.captured_build_id.clone(),
            #[cfg(target_os = "linux")]
            has_captured_memory_symbols: module.captured_memory_symbols.is_some(),
            is_python_runtime: module.is_python_runtime,
        }
    }
}

fn image_layouts(modules: &[SymModule]) -> HashMap<&Path, Vec<MappingLayout>> {
    let mut layouts = HashMap::default();
    for module in modules {
        layouts
            .entry(module.path.as_path())
            .or_insert_with(Vec::new)
            .push(MappingLayout::from(module));
    }
    layouts
}

pub(super) fn stale_image_paths(old: &[SymModule], new: &[SymModule]) -> Vec<PathBuf> {
    // Only paths that owned old state need eviction. A path present only in
    // `new` has no cached state yet.
    let old_layouts = image_layouts(old);
    let new_layouts = image_layouts(new);
    old_layouts
        .into_iter()
        .filter_map(|(path, old_layout)| {
            (new_layouts.get(path) != Some(&old_layout)).then(|| path.to_path_buf())
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MappingId(pub(super) usize);

struct OverlapIndexEntry<T> {
    range: Range<u64>,
    /// Largest range end at or before this entry in start order.
    max_end: u64,
    value: T,
}

/// Start-sorted half-open ranges that support overlapping point lookups.
///
/// The prefix maximum permits lookup to stop once no older overlapping range
/// can contain the requested address.
pub(super) struct OverlapIndex<T> {
    /// Nondecreasing range starts with prefix maxima computed in that order.
    entries: Box<[OverlapIndexEntry<T>]>,
    #[cfg(test)]
    pub(super) examined_entries: std::cell::Cell<usize>,
}

impl<T> OverlapIndex<T> {
    #[cfg(target_os = "linux")]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn new(entries: impl IntoIterator<Item = (Range<u64>, T)>) -> Self {
        let mut entries: Vec<_> = entries.into_iter().collect();
        entries.sort_by_key(|(range, _)| range.start);
        Self::from_sorted(entries)
    }

    /// Build an index from entries already sorted by nondecreasing range start.
    ///
    /// The caller must uphold the ordering precondition. Use [`Self::new`] when
    /// the input order is not already known.
    pub(super) fn from_sorted(entries: impl IntoIterator<Item = (Range<u64>, T)>) -> Self {
        let mut max_end = 0;
        Self {
            #[cfg(test)]
            examined_entries: std::cell::Cell::new(0),
            entries: entries
                .into_iter()
                .map(|(range, value)| {
                    max_end = max_end.max(range.end);
                    OverlapIndexEntry {
                        range,
                        max_end,
                        value,
                    }
                })
                .collect(),
        }
    }

    /// Return the latest-starting range that contains `address` and is accepted.
    ///
    /// Rejected overlapping values do not hide an older acceptable range.
    /// Empty ranges never match.
    pub(super) fn find(
        &self,
        address: u64,
        mut accept: impl FnMut(&T) -> bool,
    ) -> Option<(&Range<u64>, &T)> {
        #[cfg(test)]
        self.examined_entries.set(0);
        let mut index = self
            .entries
            .partition_point(|entry| entry.range.start <= address);
        while index > 0 {
            #[cfg(test)]
            self.examined_entries.set(self.examined_entries.get() + 1);
            index -= 1;
            let entry = &self.entries[index];
            if entry.range.contains(&address) && accept(&entry.value) {
                return Some((&entry.range, &entry.value));
            }
            if index == 0 || self.entries[index - 1].max_end <= address {
                break;
            }
        }
        None
    }
}

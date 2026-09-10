//! Loaded-module identity and address indexing.

use super::*;
#[cfg(target_os = "linux")]
use crate::linux::MappingBacking;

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
            is_python_runtime: module.is_python,
        }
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

pub(super) struct ModuleAddressIndexEntry {
    pub(super) start: u64,
    pub(super) end: u64,
    /// Largest end address at or before this entry in start order.
    pub(super) max_end: u64,
    pub(super) mapping: MappingId,
}

pub(super) fn build_module_address_index(modules: &[SymModule]) -> Box<[ModuleAddressIndexEntry]> {
    let mut index: Vec<_> = modules
        .iter()
        .enumerate()
        .map(|(module_index, module)| ModuleAddressIndexEntry {
            start: module.avma_range.start,
            end: module.avma_range.end,
            max_end: module.avma_range.end,
            mapping: MappingId(module_index),
        })
        .collect();
    index.sort_by_key(|entry| entry.start);
    let mut max_end = 0;
    for entry in &mut index {
        max_end = max_end.max(entry.end);
        entry.max_end = max_end;
    }
    index.into_boxed_slice()
}

pub(super) fn find_mapping(
    modules: &[SymModule],
    index: &[ModuleAddressIndexEntry],
    addr: u64,
    executable_only: bool,
) -> Option<MappingId> {
    // Start with the latest mapping whose start can contain the address. Scan
    // backward through overlaps until the prefix maximum proves that no older
    // range can reach the address. This gives later starts priority.
    let mut idx = index.partition_point(|entry| entry.start <= addr);

    while idx > 0 {
        idx -= 1;
        let entry = &index[idx];
        if addr < entry.end {
            let module = &modules[entry.mapping.0];
            if !executable_only || module.is_executable {
                return Some(entry.mapping);
            }
        }
        if idx == 0 || index[idx - 1].max_end <= addr {
            break;
        }
    }

    None
}

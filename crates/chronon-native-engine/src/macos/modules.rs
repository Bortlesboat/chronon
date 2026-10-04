//! Module loading and Mach-O section extraction for native stack unwinding on macOS.
//!
//! This module uses dyld APIs to discover loaded libraries and extracts unwind
//! information (`__unwind_info`, `__eh_frame`, `__eh_frame_hdr`) for framehop.
//! We use `task_info` to get the `dyld_all_image_infos` address, read the info
//! array from target process memory, prefer live-image section loading, and
//! fall back to on-disk Mach-O parsing when needed.

use bytemuck::{Pod, Zeroable};
use flate2::{Decompress, FlushDecompress};

use super::remote_memory::{SectionBytes, VmSubData};
use super::{check_kern_return, map_file_readonly};
use crate::error::{Error, Result};
use crate::FramehopSectionData;
use crate::{path_to_name, ModuleInfoRecord, ModuleSource};
use goblin::mach::MachO;
use mach2::message::mach_msg_type_number_t;
use mach2::port::mach_port_t;
use mach2::task::task_info;
use mach2::task_info::{task_info_t, TASK_DYLD_INFO};
use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t};
use object::macho::{LC_SEGMENT_64, MH_MAGIC_64};
use object::{CompressionFormat, FileKind, Object, ObjectSection};
use std::collections::HashMap;
use std::ffi::OsString;
use std::ops::Range;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `TASK_DYLD_INFO_COUNT` - size of `task_dyld_info` in 32-bit words
const TASK_DYLD_INFO_COUNT: mach_msg_type_number_t = 5;
const REMOTE_PATH_BUFFER_LEN: usize = 4096;

/// `task_dyld_info` structure
#[repr(C)]
#[derive(Default)]
struct TaskDyldInfo {
    addr: mach_vm_address_t,
    size: mach_vm_size_t,
    format: i32,
}

/// Prefix of the 64-bit `dyld_all_image_infos` layout through the v14
/// change timestamp. Its field order must stay in sync with `dyld_images.h`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DyldAllImageInfos {
    version: u32,
    info_array_count: u32,
    info_array: u64,   // pointer to dyld_image_info array
    notification: u64, // address of dyld notification function
    process_detached_from_shared_region: u8,
    lib_system_initialized: u8,
    _padding: [u8; 6],
    dyld_image_load_address: u64,
    jit_info: u64,                    // dyld_jit_info pointer (version >= 11)
    dyld_version: u64,                // dyld version string (version >= 12)
    error_message: u64,               // error message string (version >= 12)
    termination_flags: u64,           // termination flags (version >= 13)
    core_symbolication_shm_page: u64, // CoreSymbolication shared memory (version >= 14)
    system_order_flag: u64,           // system order flag (version >= 14)
    uuid_array_count: u64,            // count of UUIDs (version >= 14)
    uuid_array: u64,                  // pointer to UUID array (version >= 14)
    dyld_all_image_infos: u64,        // address of this structure (version >= 14)
    initial_image_count: u64,         // initial image count at startup (version >= 14)
    error_kind: u64,
    error_client_of_dylib_path: u64,
    error_target_dylib_path: u64,
    error_symbol: u64,
    shared_cache_slide: u64,
    shared_cache_uuid: [u8; 16],
    shared_cache_base_address: u64,
    info_array_change_timestamp: u64, // timestamp incremented on library changes (version >= 14)
}

const _: () = assert!(std::mem::offset_of!(DyldAllImageInfos, info_array_change_timestamp) == 184);

/// `dyld_image_info` structure
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DyldImageInfo {
    load_address: u64, // Base address where image is loaded
    file_path: u64,    // Pointer to path string
    file_mod_date: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct RemoteMachHeader64 {
    magic: u32,
    cputype: u32,
    cpusubtype: u32,
    filetype: u32,
    ncmds: u32,
    sizeofcmds: u32,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct RemoteLoadCommand {
    cmd: u32,
    cmdsize: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct RemoteSegmentCommand64 {
    cmd: u32,
    cmdsize: u32,
    segname: [u8; 16],
    vmaddr: u64,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
    maxprot: u32,
    initprot: u32,
    nsects: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct RemoteSection64 {
    sectname: [u8; 16],
    segname: [u8; 16],
    addr: u64,
    size: u64,
    offset: u32,
    align: u32,
    reloff: u32,
    nreloc: u32,
    flags: u32,
    reserved1: u32,
    reserved2: u32,
    reserved3: u32,
}

type MachoCacheKey = (PathBuf, u64);

/// Information about a loaded module/DSO in the target process.
///
/// Discovery starts with a 4 KiB placeholder range. Loading `__TEXT` replaces
/// it with the complete text-segment range for this load address.
pub struct ModuleInfo {
    /// Module name (e.g., "libpython3.12.dylib")
    pub name: String,
    /// Full path to the module file
    pub path: PathBuf,
    /// Address range in process memory (AVMA - Actual Virtual Memory Address)
    /// Half-open range in the target address space.
    pub avma_range: Range<u64>,
    /// Base address where the module is loaded
    pub base_avma: u64,
    /// Whether this is the Python runtime module
    pub is_python: bool,
    /// Mach-O section information for framehop (loaded lazily)
    section_info: Option<MachoSectionInfo>,
}

impl ModuleInfo {
    pub(crate) fn base_svma(&self) -> u64 {
        self.section_info.as_ref().map_or(0, |info| info.base_svma)
    }
}

impl ModuleInfoRecord for ModuleInfo {
    fn avma_range(&self) -> &Range<u64> {
        &self.avma_range
    }

    fn is_python(&self) -> bool {
        self.is_python
    }
}

/// Mach-O section addresses and data needed for DWARF unwinding.
///
/// The data fields are wrapped in `Arc` to enable cheap cloning when sharing
/// section info between components. This avoids redundant allocations.
#[derive(Clone, Default)]
struct MachoSectionInfo {
    /// Base stated virtual address (from Mach-O headers, typically 0 for dylibs)
    base_svma: u64,
    /// __TEXT segment range (SVMA)
    text_segment_svma: Option<Range<u64>>,
    /// __text section range (SVMA)
    text_svma: Option<Range<u64>>,
    /// __stubs section range (SVMA)
    stubs_svma: Option<Range<u64>>,
    /// __`stub_helper` section range (SVMA)
    stub_helper_svma: Option<Range<u64>>,
    /// __got section range (SVMA)
    got_svma: Option<Range<u64>>,
    /// __`unwind_info` section data (Arc-wrapped for zero-copy sharing across modules)
    unwind_info: Option<SectionBytes>,
    /// __`eh_frame` section address (SVMA) - DWARF CFI
    eh_frame_svma: Option<u64>,
    /// __`eh_frame` section data (Arc-wrapped for zero-copy sharing across modules)
    eh_frame: Option<SectionBytes>,
    /// __`eh_frame_hdr` section range (SVMA)
    eh_frame_hdr_svma: Option<Range<u64>>,
    /// __`eh_frame_hdr` section data (Arc-wrapped for zero-copy sharing across modules)
    eh_frame_hdr: Option<SectionBytes>,
    /// __`debug_frame` section data (Arc-wrapped for zero-copy sharing across modules)
    debug_frame: Option<SectionBytes>,
    /// __TEXT segment data (Arc-wrapped for zero-copy sharing across modules)
    text_segment: Option<SectionBytes>,
}

/// Manages loaded modules for a target process on macOS.
///
/// Uses dyld APIs to discover modules and loads their unwind
/// information for use with framehop.
///
/// Supports polling-based change detection via `check_for_changes()` which
/// monitors the `infoArrayChangeTimestamp` field for library load/unload events.
/// Unwind data is loaded separately for each `(path, load address)` pair.
pub struct DyldModuleManager {
    /// Mach task port for the target process
    task: mach_port_t,
    /// Target process ID
    pid: i32,

    /// Exact load instance containing the validated Python runtime.
    python_runtime_image: Option<u64>,

    /// Loaded modules
    modules: Vec<ModuleInfo>,
    /// Cached module data by `(path, base_avma)`
    macho_cache: HashMap<MachoCacheKey, MachoSectionInfo>,
    /// `dyld_all_image_infos` address (cached)
    all_image_info_addr: Option<u64>,
    /// Last observed `infoArrayChangeTimestamp` for change detection
    last_change_timestamp: u64,
    /// Raw dyld entry count, including entries whose paths could not be read.
    last_image_count: u32,
}

impl DyldModuleManager {
    /// Create a new module manager for the given task.
    #[must_use]
    pub fn new(task: mach_port_t, pid: i32, python_runtime_image: Option<u64>) -> Self {
        Self {
            task,
            pid,
            python_runtime_image,
            modules: Vec::new(),
            macho_cache: HashMap::new(),
            all_image_info_addr: None,
            last_change_timestamp: 0,
            last_image_count: 0,
        }
    }

    fn resolve_all_image_info_addr(&mut self, refresh_cached: bool) -> Result<u64> {
        if refresh_cached || self.all_image_info_addr.is_none() {
            self.all_image_info_addr = Some(self.get_all_image_info_addr()?);
        }
        self.all_image_info_addr.ok_or_else(|| Error::ModuleState {
            operation: "dyld discovery",
            detail: "image info address was not initialized".to_string(),
        })
    }

    /// Read `dyld_all_image_infos`, re-querying `TASK_DYLD_INFO` while startup
    /// still reports an empty image list.
    ///
    /// On spawned processes, an early `TASK_DYLD_INFO` snapshot can point us at
    /// a `dyld_all_image_infos` view whose image array is not populated yet. If
    /// we are still in that empty-startup state, retry `task_info` once instead
    /// of pinning the empty snapshot for the rest of the run.
    fn read_current_image_infos(&mut self) -> Result<(u64, DyldAllImageInfos)> {
        let mut info_addr = self.resolve_all_image_info_addr(self.modules.is_empty())?;
        let mut infos = self.read_all_image_infos(info_addr)?;

        if self.modules.is_empty() && infos.info_array_count == 0 {
            let refreshed_addr = self.resolve_all_image_info_addr(true)?;
            if refreshed_addr != info_addr {
                info_addr = refreshed_addr;
            }
            infos = self.read_all_image_infos(info_addr)?;
        }

        Ok((info_addr, infos))
    }

    /// Check if libraries may have changed by polling the `infoArrayChangeTimestamp`.
    ///
    /// This is a lightweight check that reads the `dyld_all_image_infos` structure
    /// to see if the change timestamp has been incremented. If so, libraries may
    /// have been loaded or unloaded.
    ///
    /// Returns `true` if a refresh is needed (libraries may have changed).
    /// Returns `false` if no change is detected or the dyld snapshot is
    /// temporarily unreadable. Transient read failures are retried later.
    ///
    /// An unreadable snapshot returns `false` and is retried on a later poll.
    pub fn check_for_changes(&mut self) -> bool {
        let infos = match self.read_current_image_infos() {
            Ok((_, infos)) => infos,
            Err(error) => {
                tracing::trace!(
                    target: "chronon::native::modules",
                    %error,
                    "dyld image state unreadable; skipping module refresh"
                );
                return false;
            }
        };

        if self.has_pending_timestamp_change(&infos) {
            return true;
        }

        infos.info_array_count != self.last_image_count
    }

    /// Refresh modules from dyld.
    ///
    /// Returns true if modules changed.
    ///
    /// # Errors
    /// Returns an error if reading dyld image information from the target process fails.
    pub fn refresh(&mut self) -> Result<bool> {
        let (_, image_infos) = self.read_current_image_infos()?;
        if image_infos.info_array == 0 {
            // dyld temporarily clears the pointer while replacing its array.
            // Leave the timestamp pending so the next poll retries the read.
            tracing::debug!(
                target: "chronon::native::modules",
                image_count = image_infos.info_array_count,
                retained_modules = self.modules.len(),
                "dyld image array unavailable; keeping previous modules"
            );
            return Ok(false);
        }
        let new_modules = self.read_image_info_array(&image_infos)?;
        let pending_section_info = self
            .modules
            .iter()
            .any(|module| module.section_info.is_none());
        let changed = new_modules.len() != self.modules.len()
            || new_modules
                .iter()
                .zip(self.modules.iter())
                .any(|(a, b)| a.path != b.path || a.base_avma != b.base_avma);

        if changed {
            self.modules = new_modules;
            self.macho_cache.clear();
        }

        self.last_image_count = image_infos.info_array_count;
        self.record_processed_timestamp(&image_infos);

        Ok(changed || pending_section_info)
    }

    fn has_pending_timestamp_change(&self, infos: &DyldAllImageInfos) -> bool {
        infos.version >= 14
            && infos.info_array_change_timestamp != 0
            && infos.info_array_change_timestamp != self.last_change_timestamp
    }

    fn record_processed_timestamp(&mut self, infos: &DyldAllImageInfos) {
        if infos.version >= 14 && infos.info_array_change_timestamp != 0 {
            self.last_change_timestamp = infos.info_array_change_timestamp;
        }
    }

    /// Get the `dyld_all_image_infos` address via `task_info`.
    fn get_all_image_info_addr(&self) -> Result<u64> {
        let mut dyld_info = TaskDyldInfo::default();
        let mut count = TASK_DYLD_INFO_COUNT;

        // SAFETY: the flavor matches `dyld_info`, and `count` gives the
        // writable buffer size in 32-bit words.
        let kr = unsafe {
            task_info(
                self.task,
                TASK_DYLD_INFO,
                &raw mut dyld_info as task_info_t,
                &raw mut count,
            )
        };
        check_kern_return(kr, "task_info(TASK_DYLD_INFO) failed")?;

        Ok(dyld_info.addr)
    }

    /// Read `dyld_all_image_infos` from the target process.
    fn read_all_image_infos(&self, addr: u64) -> Result<DyldAllImageInfos> {
        read_remote_pod(self.task, addr)
    }

    /// Read the image info array from the target process.
    fn read_image_info_array(&self, infos: &DyldAllImageInfos) -> Result<Vec<ModuleInfo>> {
        if infos.info_array_count == 0 {
            return Ok(Vec::new());
        }

        let count = infos.info_array_count as usize;
        let total_size = count
            .checked_mul(std::mem::size_of::<DyldImageInfo>())
            .ok_or(Error::IntegerOverflow("dyld image info array size"))?;
        let image_info_data =
            VmSubData::map_from_task(self.task, infos.info_array, total_size as u64)?;

        let mut modules = Vec::with_capacity(count + 1);
        for (i, chunk) in image_info_data
            .as_ref()
            .as_chunks::<{ std::mem::size_of::<DyldImageInfo>() }>()
            .0
            .iter()
            .enumerate()
        {
            let image_info = bytemuck::pod_read_unaligned::<DyldImageInfo>(chunk);

            tracing::trace!(
                name: "Mach-O image info",
                "dyld image {}: load_addr=0x{:x}, path_ptr=0x{:x}",
                i,
                image_info.load_address,
                image_info.file_path
            );

            let path_result = self.read_string(image_info.file_path);

            // For image 0 (main executable), use proc_pidpath as fallback
            let path_buf = match path_result {
                Ok(path) => Some(path),
                Err(e) => {
                    if i == 0 {
                        // Main executable - use proc_pidpath fallback
                        // dyld can omit the main image path during startup.
                        tracing::trace!(
                            name: "Mach-O segment detail",
                            "dyld image 0: path read failed ({}), using proc_pidpath fallback",
                            e
                        );
                        chronon_process::process::macos::executable_path(self.pid)?
                    } else {
                        tracing::trace!(
                            name: "Mach-O text segment",
                            "dyld image {}: failed to read path at 0x{:x}: {}",
                            i,
                            image_info.file_path,
                            e
                        );
                        None
                    }
                }
            };

            if let Some(path_buf) = path_buf {
                let name = path_to_name(&path_buf);

                let is_python = self.python_runtime_image == Some(image_info.load_address);

                tracing::trace!(
                    name: "Mach-O module parsed",
                    "dyld image {}: loaded path '{}' (is_python={})",
                    i,
                    path_buf.display(),
                    is_python
                );

                modules.push(ModuleInfo {
                    name,
                    path: path_buf,
                    avma_range: checked_svma_range(
                        image_info.load_address,
                        0x1000,
                        "dyld image placeholder range",
                    )?,
                    base_avma: image_info.load_address,
                    is_python,
                    section_info: None,
                });
            }
        }

        if infos.dyld_image_load_address != 0 {
            modules.push(ModuleInfo {
                name: "dyld".to_string(),
                path: PathBuf::from("/usr/lib/dyld"),
                avma_range: checked_svma_range(
                    infos.dyld_image_load_address,
                    0x1000,
                    "dyld placeholder range",
                )?,
                base_avma: infos.dyld_image_load_address,
                is_python: false,
                section_info: None,
            });
        }

        Ok(modules)
    }

    /// Read a null-terminated string from the target process.
    fn read_string(&self, addr: u64) -> Result<PathBuf> {
        if addr == 0 {
            return Err(Error::ModuleState {
                operation: "remote path read",
                detail: "null string pointer".to_string(),
            });
        }
        read_remote_path::<REMOTE_PATH_BUFFER_LEN>(self.task, addr)
    }

    /// Load Mach-O sections needed for unwinding from the live process image.
    ///
    /// We still consult the file on disk for `debug_frame` if the live image
    /// doesn't provide unwind sections.
    fn load_macho_sections(&mut self, path: &Path, base_avma: u64) -> Result<MachoSectionInfo> {
        let cache_key = (path.to_path_buf(), base_avma);
        if let Some(cached) = self.macho_cache.get(&cache_key) {
            return Ok(cached.clone());
        }

        let mut section_info = match load_macho_sections_from_process(self.task, base_avma) {
            Ok(info) => info,
            Err(process_err) => {
                tracing::trace!(
                    base_avma = format_args!("0x{base_avma:x}"),
                    path = %path.display(),
                    error = %process_err,
                    "live Mach-O section load failed; falling back to on-disk image"
                );

                // Spawned processes can expose the image to dyld before the
                // remote header is fully readable as a Mach-O image. Fall back
                // to the on-disk binary so symbolization still has section
                // metadata for the first successful samples.
                load_macho_sections_from_path(path)?
            }
        };
        // The live image is authoritative. Optional disk debug data must not
        // invalidate its address ranges when the file is absent or unreadable.
        if let Err(error) =
            load_debug_frame_if_needed(&mut section_info, || load_debug_frame_from_path(path))
        {
            tracing::debug!(path = %path.display(), %error, "Optional debug-frame data unavailable");
        }
        self.macho_cache.insert(cache_key, section_info.clone());
        Ok(section_info)
    }

    fn ensure_section_info_loaded(&mut self) {
        let pending: Vec<(usize, PathBuf, u64)> = self
            .modules
            .iter()
            .enumerate()
            .filter(|(_, module)| module.section_info.is_none())
            .map(|(idx, module)| (idx, module.path.clone(), module.base_avma))
            .collect();

        for (idx, path, base_avma) in pending {
            match self.load_macho_sections(&path, base_avma) {
                Ok(section_info) => self.apply_section_info(idx, section_info),
                Err(e) => {
                    tracing::trace!(
                        name: "Mach-O module loaded",
                        "Failed to load Mach-O sections from {}: {}",
                        path.display(),
                        e
                    );
                }
            }
        }
    }

    fn apply_section_info(&mut self, idx: usize, section_info: MachoSectionInfo) {
        if let Some(text_segment) = &section_info.text_segment_svma {
            let base = self.modules[idx].base_avma;
            let vmsize = text_segment.end - text_segment.start;
            self.modules[idx].avma_range = base..(base + vmsize);
        }
        self.modules[idx].section_info = Some(section_info);
    }

    /// Build framehop modules from loaded module information.
    /// Pending section data is loaded before unusable modules are omitted.
    pub fn build_framehop_modules(&mut self) -> Vec<framehop::Module<FramehopSectionData>> {
        self.ensure_section_info_loaded();
        self.modules.iter().filter_map(module_to_framehop).collect()
    }
}

/// Implement `ModuleSource` trait for generic module lookup.
///
/// This allows `DyldModuleManager` to be used with generic functions that work
/// with any module source (live processes or core files).
impl ModuleSource for DyldModuleManager {
    type Module = ModuleInfo;

    fn modules(&self) -> &[ModuleInfo] {
        &self.modules
    }
}

/// Load Mach-O sections from a file path.
///
/// # Errors
/// Returns an error if the file cannot be opened or parsed as a Mach-O binary.
// 64-bit platform: Mach-O u64 offsets/sizes fit in usize
/// Load the native slice of a thin or universal Mach-O file.
fn load_macho_sections_from_path(path: &Path) -> Result<MachoSectionInfo> {
    let mmap = map_file_readonly(path)?;
    let data = match FileKind::parse(mmap.as_ref()) {
        Ok(FileKind::MachOFat32 | FileKind::MachOFat64) => native_macho_slice(mmap.as_ref())?
            .ok_or_else(|| Error::MachOArchitectureUnavailable {
                path: path.to_path_buf(),
            })?,
        Ok(_) => mmap.as_ref(),
        Err(source) => {
            return Err(Error::MachOParse {
                path: path.to_path_buf(),
                source: Box::new(source),
            });
        }
    };
    let macho = MachO::parse(data, 0).map_err(|source| Error::MachOParse {
        path: path.to_path_buf(),
        source: Box::new(source),
    })?;
    let mut info = extract_macho_sections_from_slice(&macho, data)?;
    load_debug_frame_if_needed(&mut info, || load_debug_frame_from_slice(data))?;
    Ok(info)
}

fn read_remote_pod<T: Pod>(task: mach_port_t, addr: u64) -> Result<T> {
    let data = VmSubData::map_from_task(task, addr, std::mem::size_of::<T>() as u64)?;
    Ok(bytemuck::pod_read_unaligned(data.as_ref()))
}

fn read_remote_path<const N: usize>(task: mach_port_t, addr: u64) -> Result<PathBuf> {
    // A path without a terminator is accepted as an `N`-byte truncated path.
    let buffer = VmSubData::map_from_task(task, addr, N as u64)?;
    let readable = buffer.as_ref();
    let len = readable
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(readable.len());

    Ok(PathBuf::from(OsString::from_vec(readable[..len].to_vec())))
}

fn read_pod_from_bytes<T: Pod>(bytes: &[u8], structure: &'static str) -> Result<T> {
    let size = std::mem::size_of::<T>();
    let bytes = bytes
        .get(..size)
        .ok_or(Error::MachOTruncated { structure })?;
    Ok(bytemuck::pod_read_unaligned(bytes))
}

fn trim_fixed_name(bytes: &[u8; 16]) -> &[u8] {
    match bytes.iter().position(|&b| b == 0) {
        Some(end) => &bytes[..end],
        None => bytes,
    }
}

/// Read mapped Mach-O commands and copy the sections needed for unwinding.
fn load_macho_sections_from_process(task: mach_port_t, base_avma: u64) -> Result<MachoSectionInfo> {
    let header_data = VmSubData::map_from_task(
        task,
        base_avma,
        std::mem::size_of::<RemoteMachHeader64>() as u64,
    )?;
    let header = read_pod_from_bytes::<RemoteMachHeader64>(
        header_data.as_ref(),
        "Remote image header was truncated",
    )?;
    let magic = u32::from_le(header.magic);
    if magic != MH_MAGIC_64 {
        return Err(Error::MachOMagic {
            address: base_avma,
            magic,
        });
    }
    let header_size = std::mem::size_of::<RemoteMachHeader64>();
    let command_count = u32::from_le(header.ncmds) as usize;
    let sizeofcmds = u32::from_le(header.sizeofcmds) as usize;
    let total_header_size = header_size
        .checked_add(sizeofcmds)
        .ok_or(Error::IntegerOverflow("remote Mach-O load command size"))?;
    let header_and_command_data = match header_data.with_len(total_header_size) {
        Some(data) => data,
        None => VmSubData::map_from_task(task, base_avma, total_header_size as u64)?,
    };
    let load_commands = header_and_command_data
        .as_ref()
        .get(header_size..total_header_size)
        .ok_or(Error::MachOTruncated {
            structure: "load command table",
        })?;

    let mut info = MachoSectionInfo::default();
    let mut text_segment_size = 0u64;
    let mut offset = 0usize;

    // Only `LC_SEGMENT_64` for `__TEXT` supplies addresses used by framehop.
    for _ in 0..command_count {
        let command = read_pod_from_bytes::<RemoteLoadCommand>(
            load_commands.get(offset..).ok_or(Error::MachOTruncated {
                structure: "load command header",
            })?,
            "load command header",
        )?;
        let cmdsize = u32::from_le(command.cmdsize) as usize;
        if cmdsize < std::mem::size_of::<RemoteLoadCommand>() {
            return Err(Error::MachOLoadCommandSize { size: cmdsize });
        }
        let command_end = offset
            .checked_add(cmdsize)
            .ok_or_else(|| Error::IntegerOverflow("remote Mach-O load command offset"))?;
        let command_data = load_commands
            .get(offset..command_end)
            .ok_or(Error::MachOLoadCommandSize { size: cmdsize })?;
        offset = command_end;

        if u32::from_le(command.cmd) != LC_SEGMENT_64.0 {
            continue;
        }

        let segment = read_pod_from_bytes::<RemoteSegmentCommand64>(
            command_data,
            "Invalid Mach-O segment command size",
        )?;
        if trim_fixed_name(&segment.segname) != b"__TEXT" {
            continue;
        }

        info.base_svma = u64::from_le(segment.vmaddr);
        text_segment_size = u64::from_le(segment.vmsize);
        info.text_segment_svma = Some(checked_svma_range(
            info.base_svma,
            text_segment_size,
            "remote Mach-O text segment range",
        )?);

        let section_count = u32::from_le(segment.nsects) as usize;
        let sections_size = section_count
            .checked_mul(std::mem::size_of::<RemoteSection64>())
            .ok_or(Error::IntegerOverflow("Mach-O section table size"))?;
        let sections_offset = std::mem::size_of::<RemoteSegmentCommand64>();
        let sections_end = sections_offset
            .checked_add(sections_size)
            .ok_or(Error::IntegerOverflow("Mach-O section table end"))?;
        let sections = command_data
            .get(sections_offset..sections_end)
            .ok_or(Error::MachOSectionTableSize)?;

        for chunk in sections
            .as_chunks::<{ std::mem::size_of::<RemoteSection64>() }>()
            .0
        {
            let section = bytemuck::pod_read_unaligned::<RemoteSection64>(chunk);
            let section_name = trim_fixed_name(&section.sectname);
            let svma = u64::from_le(section.addr);
            let size = u64::from_le(section.size);

            match section_name {
                b"__text" => {
                    info.text_svma = Some(checked_svma_range(
                        svma,
                        size,
                        "remote Mach-O text section range",
                    )?);
                }
                b"__stubs" => {
                    info.stubs_svma = Some(checked_svma_range(
                        svma,
                        size,
                        "remote Mach-O stubs section range",
                    )?);
                }
                b"__stub_helper" => {
                    info.stub_helper_svma = Some(checked_svma_range(
                        svma,
                        size,
                        "remote Mach-O stub helper section range",
                    )?);
                }
                b"__got" => {
                    info.got_svma = Some(checked_svma_range(
                        svma,
                        size,
                        "remote Mach-O GOT section range",
                    )?);
                }
                b"__unwind_info" | b"__eh_frame" | b"__eh_frame_hdr" if size > 0 => {
                    let avma = svma
                        .checked_sub(info.base_svma)
                        .and_then(|section_offset| base_avma.checked_add(section_offset))
                        .ok_or_else(|| Error::MachOSectionMapping {
                            name: String::from_utf8_lossy(section_name).into_owned(),
                        })?;
                    let section_data =
                        SectionBytes::remapped(VmSubData::map_from_task(task, avma, size)?);
                    match section_name {
                        b"__unwind_info" => {
                            info.unwind_info = Some(section_data);
                        }
                        b"__eh_frame" => {
                            info.eh_frame_svma = Some(svma);
                            info.eh_frame = Some(section_data);
                        }
                        b"__eh_frame_hdr" => {
                            info.eh_frame_hdr_svma = Some(checked_svma_range(
                                svma,
                                size,
                                "remote Mach-O eh_frame_hdr range",
                            )?);
                            info.eh_frame_hdr = Some(section_data);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    if text_segment_size > 0 {
        info.text_segment = Some(SectionBytes::remapped(VmSubData::map_from_task(
            task,
            base_avma,
            text_segment_size,
        )?));
    }

    Ok(info)
}

/// Extract the native-architecture slice from a (possibly fat) Mach-O binary.
///
/// Returns `Some(data)` unchanged for thin binaries and `None` when no
/// matching architecture is found in a universal binary.
pub(crate) fn native_macho_slice(data: &[u8]) -> Result<Option<&[u8]>> {
    use object::macho;
    use object::read::macho::FatArch;

    #[cfg(target_arch = "aarch64")]
    const TARGET_CPU: macho::CpuType = macho::CPU_TYPE_ARM64;
    #[cfg(target_arch = "x86_64")]
    const TARGET_CPU: macho::CpuType = macho::CPU_TYPE_X86_64;

    fn find_arch<'d, A: FatArch>(
        arches: &[A],
        data: &'d [u8],
        target: macho::CpuType,
    ) -> Result<Option<&'d [u8]>> {
        for arch in arches {
            if arch.cputype() == target {
                return arch
                    .data(data)
                    .map(Some)
                    .map_err(|source| Error::MachODataError {
                        operation: "read architecture slice from",
                        source: Box::new(source),
                    });
            }
        }
        Ok(None)
    }

    match FileKind::parse(data).map_err(|source| Error::MachODataError {
        operation: "identify",
        source: Box::new(source),
    })? {
        FileKind::MachOFat32 => {
            use object::read::macho::MachOFatFile32;
            let fat = MachOFatFile32::parse(data).map_err(|source| Error::MachODataError {
                operation: "parse fat 32-bit",
                source: Box::new(source),
            })?;
            find_arch(fat.arches(), data, TARGET_CPU)
        }
        FileKind::MachOFat64 => {
            use object::read::macho::MachOFatFile64;
            let fat = MachOFatFile64::parse(data).map_err(|source| Error::MachODataError {
                operation: "parse fat 64-bit",
                source: Box::new(source),
            })?;
            find_arch(fat.arches(), data, TARGET_CPU)
        }
        _ => Ok(Some(data)),
    }
}

fn load_debug_frame_from_path(path: &Path) -> Result<Option<SectionBytes>> {
    let mmap = map_file_readonly(path)?;
    match native_macho_slice(mmap.as_ref())? {
        Some(data) => load_debug_frame_from_slice(data),
        None => Ok(None),
    }
}

fn load_debug_frame_if_needed(
    info: &mut MachoSectionInfo,
    loader: impl FnOnce() -> Result<Option<SectionBytes>>,
) -> Result<()> {
    if info.unwind_info.is_none() && info.eh_frame.is_none() && info.debug_frame.is_none() {
        info.debug_frame = loader()?;
    }
    Ok(())
}

fn load_debug_frame_from_slice(data: &[u8]) -> Result<Option<SectionBytes>> {
    let obj = object::File::parse(data).map_err(|source| Error::MachODataError {
        operation: "parse debug object from",
        source: Box::new(source),
    })?;
    let debug_frame_section = obj
        .section_by_name("__debug_frame")
        .or_else(|| obj.section_by_name(".debug_frame"));
    let Some(debug_frame_section) = debug_frame_section else {
        return Ok(None);
    };
    let compressed_range = debug_frame_section
        .compressed_file_range()
        .map_err(|source| Error::MachODataError {
            operation: "read debug frame range from",
            source: Box::new(source),
        })?;

    match compressed_range.format {
        CompressionFormat::None => {
            let range = checked_file_range(
                compressed_range.offset,
                compressed_range.uncompressed_size,
                data.len(),
                "Mach-O debug frame range",
            )?;
            Ok(Some(SectionBytes::owned(Arc::from(&data[range]))))
        }
        CompressionFormat::Zlib => {
            let range = checked_file_range(
                compressed_range.offset,
                compressed_range.compressed_size,
                data.len(),
                "Mach-O compressed debug frame range",
            )?;
            let compressed = &data[range];
            let decompressed_size = usize::try_from(compressed_range.uncompressed_size)
                .map_err(|_| Error::IntegerOverflow("Mach-O debug frame size"))?;
            let mut decompressed = Vec::with_capacity(decompressed_size);
            let mut decompress = Decompress::new(true);
            decompress
                .decompress_vec(compressed, &mut decompressed, FlushDecompress::Finish)
                .map_err(|source| Error::MachODataError {
                    operation: "decompress debug frame from",
                    source: Box::new(source),
                })?;
            Ok(Some(SectionBytes::owned(Arc::from(decompressed))))
        }
        CompressionFormat::Unknown => Ok(None),
        _ => Ok(None),
    }
}

/// Extract sections from a parsed Mach-O using a byte slice.
/// This is used for both regular binaries and fat binary slices.
// 64-bit platform: Mach-O u64 offsets/sizes fit in usize
fn checked_svma_range(start: u64, size: u64, context: &'static str) -> Result<Range<u64>> {
    let end = start
        .checked_add(size)
        .ok_or(Error::IntegerOverflow(context))?;
    Ok(start..end)
}

fn checked_file_range(
    offset: u64,
    size: u64,
    data_len: usize,
    context: &'static str,
) -> Result<Range<usize>> {
    let start = usize::try_from(offset).map_err(|_| Error::IntegerOverflow(context))?;
    let len = usize::try_from(size).map_err(|_| Error::IntegerOverflow(context))?;
    let end = start
        .checked_add(len)
        .ok_or(Error::IntegerOverflow(context))?;
    if end > data_len {
        return Err(Error::MachORangeOutOfBounds {
            context,
            start,
            end,
            file_size: data_len,
        });
    }
    Ok(start..end)
}

fn extract_macho_sections_from_slice(macho: &MachO, data: &[u8]) -> Result<MachoSectionInfo> {
    let mut info = MachoSectionInfo::default();

    // Find __TEXT segment for base SVMA
    // File offsets select owned bytes. VM addresses remain in SVMA
    // coordinates until the module load address is applied.
    for seg in &macho.segments {
        let name = seg.name().map_err(|source| Error::MachODataSource {
            context: "segment name",
            source,
        })?;
        if name == "__TEXT" {
            info.base_svma = seg.vmaddr;
            info.text_segment_svma = Some(checked_svma_range(
                seg.vmaddr,
                seg.vmsize,
                "Mach-O text segment range",
            )?);

            let file_range = checked_file_range(
                seg.fileoff,
                seg.filesize,
                data.len(),
                "Mach-O text segment file range",
            )?;
            info.text_segment = Some(SectionBytes::owned(Arc::from(&data[file_range])));
        }
    }

    for seg in &macho.segments {
        let sections = seg.sections().map_err(|source| Error::MachODataSource {
            context: "section table",
            source,
        })?;
        for (section, _) in sections {
            let sectname = section.name().map_err(|source| Error::MachODataSource {
                context: "section name",
                source,
            })?;
            let addr = section.addr;
            let size = section.size;
            let svma_range = checked_svma_range(addr, size, "Mach-O section address range")?;
            let section_data = || -> Result<SectionBytes> {
                let file_range = checked_file_range(
                    u64::from(section.offset),
                    size,
                    data.len(),
                    "Mach-O section file range",
                )?;
                Ok(SectionBytes::owned(Arc::from(&data[file_range])))
            };

            match sectname {
                "__text" => {
                    info.text_svma = Some(svma_range);
                }
                "__stubs" => {
                    info.stubs_svma = Some(svma_range);
                }
                "__stub_helper" => {
                    info.stub_helper_svma = Some(svma_range);
                }
                "__got" => {
                    info.got_svma = Some(svma_range);
                }
                "__unwind_info" => {
                    info.unwind_info = Some(section_data()?);
                }
                "__eh_frame" => {
                    info.eh_frame_svma = Some(addr);
                    info.eh_frame = Some(section_data()?);
                }
                "__eh_frame_hdr" => {
                    info.eh_frame_hdr_svma = Some(svma_range);
                    info.eh_frame_hdr = Some(section_data()?);
                }
                _ => {}
            }
        }
    }

    Ok(info)
}

/// Convert a `ModuleInfo` to a framehop Module.
///
/// An EH-frame address without bytes gets a one-byte range so framehop still
/// receives the recorded address.
fn module_to_framehop(module: &ModuleInfo) -> Option<framehop::Module<FramehopSectionData>> {
    let section_info = module.section_info.as_ref()?;

    let explicit_info = framehop::ExplicitModuleSectionInfo {
        base_svma: section_info.base_svma,
        text_svma: section_info.text_svma.clone(),
        text: None,
        stubs_svma: section_info.stubs_svma.clone(),
        stub_helper_svma: section_info.stub_helper_svma.clone(),
        got_svma: section_info.got_svma.clone(),
        unwind_info: section_info.unwind_info.clone(),
        eh_frame_svma: section_info.eh_frame_svma.and_then(|a| {
            let size = section_info.eh_frame.as_ref().map_or(1, |d| d.len() as u64);
            a.checked_add(size).map(|end| a..end)
        }),
        eh_frame: section_info.eh_frame.clone(),
        eh_frame_hdr_svma: section_info.eh_frame_hdr_svma.clone(),
        eh_frame_hdr: section_info.eh_frame_hdr.clone(),
        debug_frame: section_info.debug_frame.clone(),
        text_segment_svma: section_info.text_segment_svma.clone(),
        text_segment: section_info.text_segment.clone(),
    };

    Some(framehop::Module::new(
        module.name.clone(),
        module.avma_range.clone(),
        module.base_avma,
        explicit_info,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use goblin::mach::Mach;
    use memmap2::Mmap;
    use std::fs::File;

    #[test]
    fn test_dyld_all_image_infos_struct_size() {
        assert_eq!(std::mem::size_of::<DyldAllImageInfos>(), 192);
    }

    #[test]
    fn test_dyld_image_info_struct_size() {
        // DyldImageInfo has 3 u64 fields
        let size = std::mem::size_of::<DyldImageInfo>();
        assert_eq!(size, 24, "DyldImageInfo should be 24 bytes (3 x u64)");
    }

    #[test]
    fn test_task_dyld_info_struct_size() {
        assert_eq!(std::mem::size_of::<TaskDyldInfo>(), 24);
    }

    #[test]
    fn test_get_executable_path_self() {
        // Test getting our own executable path
        // process::id() returns u32 but Unix PIDs are i32; safe for valid PIDs
        let pid = std::process::id() as i32;
        let Ok(Some(path)) = chronon_process::process::macos::executable_path(pid) else {
            panic!("should get executable path for self");
        };
        assert!(path.exists(), "Executable path should exist");
    }

    #[test]
    fn test_get_executable_path_invalid_pid() {
        // Test with invalid PID
        let path = chronon_process::process::macos::executable_path(-1);
        assert!(matches!(path, Ok(None)), "invalid PID should return None");
    }

    #[test]
    fn test_parse_system_dylib() {
        let executable = std::env::current_exe().expect("locate current executable");
        let file = File::open(executable).expect("open current executable");
        // SAFETY: the test keeps the executable open and does not modify it
        // while the read-only mapping exists.
        let mmap = unsafe { Mmap::map(&file) }.expect("map current executable");
        Mach::parse(&mmap).expect("parse current executable as Mach-O");
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn live_module_covers_dlopen() {
        // SAFETY: look up the function without calling it. The current task
        // port is valid for reading our own loaded image headers and sections.
        let (address, task) = unsafe {
            (
                libc::dlsym(libc::RTLD_DEFAULT, c"dlopen".as_ptr()) as u64,
                mach2::traps::mach_task_self(),
            )
        };
        assert_ne!(address, 0);
        let mut manager = DyldModuleManager::new(task, std::process::id() as i32, None);
        manager.refresh().unwrap();
        manager.build_framehop_modules();
        assert!(
            manager.modules().iter().any(|module| {
                module.path.ends_with("libdyld.dylib") && module.avma_range.contains(&address)
            }),
            "Loaded libdyld function is missing from the module address ranges"
        );
    }

    #[test]
    fn missing_optional_disk_debug_data_preserves_live_text() {
        // A valid live text segment with no unwind sections forces the optional
        // disk lookup. The disk path is absent, independently of the host SDK.
        let mut header = RemoteMachHeader64::zeroed();
        header.magic = MH_MAGIC_64.to_le();
        header.ncmds = 1u32.to_le();
        header.sizeofcmds = (std::mem::size_of::<RemoteSegmentCommand64>() as u32).to_le();
        let mut segment = RemoteSegmentCommand64::zeroed();
        segment.cmd = LC_SEGMENT_64.0.to_le();
        segment.cmdsize = (std::mem::size_of::<RemoteSegmentCommand64>() as u32).to_le();
        segment.segname[..6].copy_from_slice(b"__TEXT");
        segment.vmsize = 4096u64.to_le();
        segment.filesize = 4096u64.to_le();
        let mut image = vec![0u8; 4096];
        let header_size = std::mem::size_of::<RemoteMachHeader64>();
        let segment_size = std::mem::size_of::<RemoteSegmentCommand64>();
        image[..header_size].copy_from_slice(bytemuck::bytes_of(&header));
        image[header_size..header_size + segment_size]
            .copy_from_slice(bytemuck::bytes_of(&segment));
        let task =
            chronon_process::process::macos::get_task_for_pid(std::process::id() as i32).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let missing_path = directory.path().join("missing.dylib");
        assert!(!missing_path.exists());
        let mut manager = DyldModuleManager::new(task.raw(), std::process::id() as i32, None);
        let sections = manager
            .load_macho_sections(&missing_path, image.as_ptr() as u64)
            .expect("optional disk failure must preserve the valid live text segment");
        assert_eq!(sections.base_svma, 0);
        assert_eq!(sections.text_segment_svma, Some(0..4096));
        assert_eq!(sections.text_segment.as_ref().unwrap().as_ref(), &*image);
        assert!(sections.unwind_info.is_none());
        assert!(sections.eh_frame.is_none());
        assert!(sections.debug_frame.is_none());
    }
}

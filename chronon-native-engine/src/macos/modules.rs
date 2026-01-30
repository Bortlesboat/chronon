//! Module loading and Mach-O section extraction for native stack unwinding on macOS.
//!
//! This module uses dyld APIs to discover loaded libraries and extracts unwind
//! information (__`unwind_info`, __`eh_frame`) for framehop. We use `task_info` to get
//! the `dyld_all_image_infos` address, read the info array from target process
//! memory, parse Mach-O headers from disk to extract unwind sections, and build
//! framehop Module objects for stack unwinding.

use bytemuck::{Pod, Zeroable};

use super::check_kern_return;
use crate::error::{Error, Result};
use crate::{is_python_module, path_to_name, ModuleInfoRecord, ModuleSource};
use goblin::mach::{Mach, MachO};
use mach2::message::mach_msg_type_number_t;
use mach2::port::mach_port_t;
use mach2::task::task_info;
use mach2::task_info::{task_info_t, TASK_DYLD_INFO};
use mach2::vm::mach_vm_read_overwrite;
use mach2::vm_types::{mach_vm_address_t, mach_vm_size_t};
use memmap2::Mmap;
use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `TASK_DYLD_INFO_COUNT` - size of `task_dyld_info` in 32-bit words
const TASK_DYLD_INFO_COUNT: mach_msg_type_number_t = 5;

/// Maximum path length for `proc_pidpath`
const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

extern "C" {
    fn proc_pidpath(pid: i32, buffer: *mut libc::c_char, buffersize: u32) -> i32;
}

/// Get the executable path for a process using `proc_pidpath`.
fn get_executable_path(pid: i32) -> Option<PathBuf> {
    let mut buffer = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
    // Buffer length fits in u32 (PROC_PIDPATHINFO_MAXSIZE is small)
    let ret = unsafe {
        proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast::<libc::c_char>(),
            buffer.len() as u32,
        )
    };

    if ret > 0 {
        // ret is the length of the path
        let path = unsafe { CStr::from_ptr(buffer.as_ptr().cast::<libc::c_char>()) };
        path.to_str().ok().map(PathBuf::from)
    } else {
        None
    }
}

/// `task_dyld_info` structure
#[repr(C)]
#[derive(Default, Debug)]
struct TaskDyldInfo {
    addr: mach_vm_address_t,
    size: mach_vm_size_t,
    format: i32,
}

/// Simplified `dyld_all_image_infos` structure (partial - we only need a few fields)
/// Full definition is in `dyld_images.h`
///
/// Note: We need to read up to `infoArrayChangeTimestamp` for polling-based
/// change detection. The actual struct layout is:
///   version: u32
///   infoArrayCount: u32
///   infoArray: ptr
///   notification: ptr
///   processDetachedFromSharedRegion: bool (1 byte)
///   libSystemInitialized: bool (1 byte)
///   padding: [u8; 6]
///   dyldImageLoadAddress: ptr
///   ... more fields ...
///   infoArrayChangeTimestamp: u64 (at offset ~0x48 on 64-bit)
#[repr(C)]
#[derive(Debug, Default)]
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
    info_array_change_timestamp: u64, // timestamp incremented on library changes (version >= 14)
}

/// `dyld_image_info` structure
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
struct DyldImageInfo {
    load_address: u64, // Base address where image is loaded
    file_path: u64,    // Pointer to path string
    file_mod_date: u64,
}

/// Information about a loaded module/DSO in the target process.
#[derive(Debug, Clone)]
pub struct ModuleInfo {
    /// Module name (e.g., "libpython3.12.dylib")
    pub name: String,

    /// Full path to the module file
    pub path: PathBuf,

    /// Address range in process memory (AVMA - Actual Virtual Memory Address)
    pub avma_range: Range<u64>,

    /// Base address where the module is loaded
    pub base_avma: u64,

    /// Whether this is the Python runtime module
    pub is_python: bool,

    /// Mach-O section information for framehop (loaded lazily)
    pub section_info: Option<MachoSectionInfo>,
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
#[derive(Debug, Clone)]
pub struct MachoSectionInfo {
    /// Base stated virtual address (from Mach-O headers, typically 0 for dylibs)
    pub base_svma: u64,

    /// __TEXT segment range (SVMA)
    pub text_segment_svma: Option<Range<u64>>,

    /// __text section range (SVMA)
    pub text_svma: Option<Range<u64>>,

    /// __stubs section range (SVMA)
    pub stubs_svma: Option<Range<u64>>,

    /// __`stub_helper` section range (SVMA)
    pub stub_helper_svma: Option<Range<u64>>,

    /// __got section range (SVMA)
    pub got_svma: Option<Range<u64>>,

    /// __`unwind_info` section address (SVMA) - Apple's compact unwind format
    pub unwind_info_svma: Option<u64>,

    /// __`unwind_info` section data (Arc-wrapped for zero-copy sharing across modules)
    pub unwind_info: Option<Arc<[u8]>>,

    /// __`eh_frame` section address (SVMA) - DWARF CFI
    pub eh_frame_svma: Option<u64>,

    /// __`eh_frame` section data (Arc-wrapped for zero-copy sharing across modules)
    pub eh_frame: Option<Arc<[u8]>>,

    /// __TEXT segment data (Arc-wrapped for zero-copy sharing across modules)
    pub text_segment: Option<Arc<[u8]>>,
}

/// Manages loaded modules for a target process on macOS.
///
/// Uses dyld APIs to discover modules and loads their unwind
/// information for use with framehop.
///
/// Supports polling-based change detection via `check_for_changes()` which
/// monitors the `infoArrayChangeTimestamp` field for library load/unload events.
pub struct DyldModuleManager {
    /// Mach task port for the target process
    task: mach_port_t,

    /// Target process ID
    pid: i32,

    /// Loaded modules
    modules: Vec<ModuleInfo>,

    /// Generation counter for cache invalidation
    generation: u64,

    /// Cached module data by path
    macho_cache: HashMap<PathBuf, MachoSectionInfo>,

    /// `dyld_all_image_infos` address (cached)
    all_image_info_addr: Option<u64>,

    /// Cached `notification` address from `dyld_all_image_infos`
    notification_addr: Option<u64>,

    /// Last observed `infoArrayChangeTimestamp` for change detection
    last_change_timestamp: u64,
}

impl DyldModuleManager {
    /// Create a new module manager for the given task.
    #[must_use]
    pub fn new(task: mach_port_t, pid: i32) -> Self {
        Self {
            task,
            pid,
            modules: Vec::new(),
            generation: 0,
            macho_cache: HashMap::new(),
            all_image_info_addr: None,
            notification_addr: None,
            last_change_timestamp: 0,
        }
    }

    /// Check if libraries may have changed by polling the `infoArrayChangeTimestamp`.
    ///
    /// This is a lightweight check that reads the `dyld_all_image_infos` structure
    /// to see if the change timestamp has been incremented. If so, libraries may
    /// have been loaded or unloaded.
    ///
    /// Returns `true` if a refresh is needed (libraries may have changed).
    /// Returns `false` if no change detected.
    pub fn check_for_changes(&mut self) -> bool {
        // Get dyld_all_image_infos address
        let info_addr = match self.all_image_info_addr {
            Some(addr) => addr,
            None => match self.get_all_image_info_addr() {
                Ok(addr) => {
                    self.all_image_info_addr = Some(addr);
                    addr
                }
                Err(_) => return false,
            },
        };

        // Read the current info
        let infos = match self.read_all_image_infos(info_addr) {
            Ok(infos) => infos,
            Err(_) => return false,
        };

        // Check if timestamp has changed (only valid for version >= 14)
        if infos.version >= 14 && infos.info_array_change_timestamp != 0 {
            if infos.info_array_change_timestamp != self.last_change_timestamp {
                self.last_change_timestamp = infos.info_array_change_timestamp;
                return true;
            }
        } else {
            // Fallback for older dyld: check if image count changed
            // This is less reliable but better than nothing
            let current_count = infos.info_array_count as usize;
            if current_count != self.modules.len() {
                return true;
            }
        }

        false
    }

    /// Get the current generation (incremented on each refresh).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Get the Mach task port.
    #[must_use]
    pub fn task(&self) -> mach_port_t {
        self.task
    }

    /// Get the `notification` address from `dyld_all_image_infos`.
    ///
    /// This is the address of the function that dyld calls whenever libraries
    /// are loaded or unloaded. Returns `None` if the address hasn't been read yet
    /// or if it's null.
    pub fn notification_address(&mut self) -> Option<u64> {
        if let Some(addr) = self.notification_addr {
            return if addr != 0 { Some(addr) } else { None };
        }

        // Need to read it from dyld_all_image_infos
        let info_addr = match self.all_image_info_addr {
            Some(addr) => addr,
            None => match self.get_all_image_info_addr() {
                Ok(addr) => {
                    self.all_image_info_addr = Some(addr);
                    addr
                }
                Err(_) => return None,
            },
        };

        match self.read_all_image_infos(info_addr) {
            Ok(infos) => {
                self.notification_addr = Some(infos.notification);
                if infos.notification != 0 {
                    Some(infos.notification)
                } else {
                    None
                }
            }
            Err(_) => None,
        }
    }

    /// Refresh modules from dyld.
    ///
    /// Returns true if modules changed.
    ///
    /// # Errors
    /// Returns an error if reading dyld image information from the target process fails.
    #[tracing::instrument(name = "Refresh dyld modules", level = "debug", skip(self))]
    pub fn refresh(&mut self) -> Result<bool> {
        // Get dyld_all_image_infos address
        let info_addr = if let Some(addr) = self.all_image_info_addr {
            addr
        } else {
            let addr = self.get_all_image_info_addr()?;
            self.all_image_info_addr = Some(addr);
            addr
        };

        let image_infos = self.read_all_image_infos(info_addr)?;
        let new_modules = self.read_image_info_array(&image_infos)?;
        let changed = new_modules.len() != self.modules.len()
            || new_modules
                .iter()
                .zip(self.modules.iter())
                .any(|(a, b)| a.path != b.path || a.base_avma != b.base_avma);

        if changed {
            self.modules = new_modules;
            self.generation += 1;

            // Load Mach-O sections for new modules
            let paths_to_load: Vec<(usize, PathBuf)> = self
                .modules
                .iter()
                .enumerate()
                .filter(|(_, m)| m.section_info.is_none())
                .map(|(i, m)| (i, m.path.clone()))
                .collect();

            for (idx, path) in paths_to_load {
                match self.load_macho_sections(&path) {
                    Ok(section_info) => {
                        if let Some(text_segment) = &section_info.text_segment_svma {
                            let base = self.modules[idx].base_avma;
                            let vmsize = text_segment.end - text_segment.start;
                            self.modules[idx].avma_range = base..(base + vmsize);
                            tracing::trace!(
                                name: "Mach-O segment found",
                                "Updated avma_range for {}: 0x{:x}..0x{:x}",
                                path.display(),
                                base,
                                base + vmsize
                            );
                        }
                        self.modules[idx].section_info = Some(section_info);
                    }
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

        Ok(changed)
    }

    /// Get the `dyld_all_image_infos` address via `task_info`.
    fn get_all_image_info_addr(&self) -> Result<u64> {
        let mut dyld_info = TaskDyldInfo::default();
        let mut count = TASK_DYLD_INFO_COUNT;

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
        let mut infos = DyldAllImageInfos::default();
        let size = std::mem::size_of::<DyldAllImageInfos>();
        let mut bytes_read: mach_vm_size_t = 0;

        let kr = unsafe {
            mach_vm_read_overwrite(
                self.task,
                addr as mach_vm_address_t,
                size as mach_vm_size_t,
                &raw mut infos as mach_vm_address_t,
                &raw mut bytes_read,
            )
        };
        check_kern_return(
            kr,
            &format!("Failed to read dyld_all_image_infos at 0x{addr:x}"),
        )?;

        Ok(infos)
    }

    /// Read the image info array from the target process.
    fn read_image_info_array(&self, infos: &DyldAllImageInfos) -> Result<Vec<ModuleInfo>> {
        if infos.info_array == 0 || infos.info_array_count == 0 {
            return Ok(Vec::new());
        }

        let count = infos.info_array_count as usize;
        let entry_size = std::mem::size_of::<DyldImageInfo>();
        let total_size = count * entry_size;

        let mut buffer = vec![0u8; total_size];
        let mut bytes_read: mach_vm_size_t = 0;

        let kr = unsafe {
            mach_vm_read_overwrite(
                self.task,
                infos.info_array as mach_vm_address_t,
                total_size as mach_vm_size_t,
                buffer.as_mut_ptr() as mach_vm_address_t,
                &raw mut bytes_read,
            )
        };
        check_kern_return(
            kr,
            &format!(
                "Failed to read image info array at 0x{:x}",
                infos.info_array
            ),
        )?;

        let mut modules = Vec::with_capacity(count);

        for i in 0..count {
            let offset = i * entry_size;
            let image_info: DyldImageInfo =
                *bytemuck::from_bytes(&buffer[offset..offset + entry_size]);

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
                Ok(path) => Some(PathBuf::from(path)),
                Err(e) => {
                    if i == 0 {
                        // Main executable - use proc_pidpath fallback
                        tracing::trace!(
                            name: "Mach-O segment detail",
                            "dyld image 0: path read failed ({}), using proc_pidpath fallback",
                            e
                        );
                        get_executable_path(self.pid)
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

                let is_python = is_python_module(&name);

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
                    avma_range: image_info.load_address..(image_info.load_address + 0x1000),
                    base_avma: image_info.load_address,
                    is_python,
                    section_info: None,
                });
            }
        }

        Ok(modules)
    }

    /// Read a null-terminated string from the target process.
    fn read_string(&self, addr: u64) -> Result<String> {
        if addr == 0 {
            return Err(Error::RuntimeError("Null string pointer".to_string()));
        }

        // Read up to 4KB for the path
        let max_len = 4096;
        let mut buffer = vec![0u8; max_len];
        let mut bytes_read: mach_vm_size_t = 0;

        let kr = unsafe {
            mach_vm_read_overwrite(
                self.task,
                addr as mach_vm_address_t,
                max_len as mach_vm_size_t,
                buffer.as_mut_ptr() as mach_vm_address_t,
                &raw mut bytes_read,
            )
        };
        check_kern_return(kr, &format!("Failed to read string at 0x{addr:x}"))?;

        // Find null terminator
        // 64-bit platform: Mach byte count fits in usize
        let len = buffer
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(bytes_read as usize);
        buffer.truncate(len);

        String::from_utf8(buffer)
            .map_err(|e| Error::RuntimeError(format!("Invalid UTF-8 in path: {e}")))
    }

    /// Load Mach-O sections needed for unwinding from a file.
    fn load_macho_sections(&mut self, path: &Path) -> Result<MachoSectionInfo> {
        if let Some(cached) = self.macho_cache.get(path) {
            return Ok(cached.clone());
        }

        let section_info = load_macho_sections_from_path(path)?;
        self.macho_cache
            .insert(path.to_path_buf(), section_info.clone());
        Ok(section_info)
    }

    /// Build framehop modules from loaded module information.
    #[tracing::instrument(
        name = "Build framehop module list (macOS)",
        level = "debug",
        skip(self)
    )]
    pub fn build_framehop_modules(&self) -> Vec<framehop::Module<Arc<[u8]>>> {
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
#[tracing::instrument(name = "Load Mach-O unwind sections", level = "debug", skip(), fields(path = %path.display()))]
pub fn load_macho_sections_from_path(path: &Path) -> Result<MachoSectionInfo> {
    let file = File::open(path).map_err(Error::Io)?;
    let mmap = unsafe { Mmap::map(&file) }.map_err(Error::Io)?;

    let mach = Mach::parse(&mmap).map_err(|e| {
        Error::RuntimeError(format!("Failed to parse Mach-O {}: {}", path.display(), e))
    })?;

    match mach {
        Mach::Binary(macho) => Ok(extract_macho_sections(&macho, &mmap)),
        Mach::Fat(fat) => {
            // For fat binaries, find the slice matching the current architecture
            #[cfg(target_arch = "x86_64")]
            let target_arch = goblin::mach::cputype::CPU_TYPE_X86_64;
            #[cfg(target_arch = "aarch64")]
            let target_arch = goblin::mach::cputype::CPU_TYPE_ARM64;

            for arch in fat.iter_arches() {
                let arch = arch.map_err(|e| {
                    Error::RuntimeError(format!("Failed to iterate fat arches: {e}"))
                })?;

                if arch.cputype() == target_arch {
                    let slice_start = arch.offset as usize;
                    let slice_end = (arch.offset + arch.size) as usize;
                    let data = &mmap[slice_start..slice_end];
                    let macho = MachO::parse(data, 0).map_err(|e| {
                        Error::RuntimeError(format!("Failed to parse Mach-O slice: {e}"))
                    })?;
                    return Ok(extract_macho_sections_from_slice(&macho, data));
                }
            }

            Err(Error::RuntimeError(format!(
                "No matching architecture found in fat binary {}",
                path.display()
            )))
        }
    }
}

/// Extract sections from a parsed Mach-O using memory-mapped data.
fn extract_macho_sections(macho: &MachO, mmap: &Mmap) -> MachoSectionInfo {
    extract_macho_sections_from_slice(macho, mmap.as_ref())
}

/// Extract sections from a parsed Mach-O using a byte slice.
/// This is used for both regular binaries and fat binary slices.
// 64-bit platform: Mach-O u64 offsets/sizes fit in usize
fn extract_macho_sections_from_slice(macho: &MachO, data: &[u8]) -> MachoSectionInfo {
    let mut info = MachoSectionInfo {
        base_svma: 0,
        text_segment_svma: None,
        text_svma: None,
        stubs_svma: None,
        stub_helper_svma: None,
        got_svma: None,
        unwind_info_svma: None,
        unwind_info: None,
        eh_frame_svma: None,
        eh_frame: None,
        text_segment: None,
    };

    // Find __TEXT segment for base SVMA
    for seg in &macho.segments {
        let name = seg.name().unwrap_or("");
        if name == "__TEXT" {
            info.base_svma = seg.vmaddr;
            info.text_segment_svma = Some(seg.vmaddr..(seg.vmaddr + seg.vmsize));

            // Read TEXT segment data for instruction analysis
            let fileoff = seg.fileoff as usize;
            let filesize = seg.filesize as usize;
            if fileoff + filesize <= data.len() {
                info.text_segment = Some(Arc::from(data[fileoff..fileoff + filesize].to_vec()));
            }
        }
    }

    for seg in &macho.segments {
        for (section, _) in seg.sections().unwrap_or_default() {
            let sectname = section.name().unwrap_or("");
            let addr = section.addr;
            let size = section.size;
            let offset = section.offset as usize;

            let section_data = if offset + size as usize <= data.len() {
                Some(Arc::from(data[offset..offset + size as usize].to_vec()))
            } else {
                None
            };

            match sectname {
                "__text" => {
                    info.text_svma = Some(addr..(addr + size));
                }
                "__stubs" => {
                    info.stubs_svma = Some(addr..(addr + size));
                }
                "__stub_helper" => {
                    info.stub_helper_svma = Some(addr..(addr + size));
                }
                "__got" => {
                    info.got_svma = Some(addr..(addr + size));
                }
                "__unwind_info" => {
                    info.unwind_info_svma = Some(addr);
                    info.unwind_info = section_data;
                }
                "__eh_frame" => {
                    info.eh_frame_svma = Some(addr);
                    info.eh_frame = section_data;
                }
                _ => {}
            }
        }
    }

    info
}

/// Convert a `ModuleInfo` to a framehop Module.
#[tracing::instrument(name = "Convert Mach-O module to framehop", level = "trace", skip(module), fields(name = %module.name))]
pub fn module_to_framehop(module: &ModuleInfo) -> Option<framehop::Module<Arc<[u8]>>> {
    let section_info = module.section_info.as_ref()?;

    let explicit_info = framehop::ExplicitModuleSectionInfo {
        base_svma: section_info.base_svma,
        text_svma: section_info.text_svma.clone(),
        text: None,
        stubs_svma: section_info.stubs_svma.clone(),
        stub_helper_svma: section_info.stub_helper_svma.clone(),
        got_svma: section_info.got_svma.clone(),
        unwind_info: section_info.unwind_info.clone(),
        eh_frame_svma: section_info.eh_frame_svma.map(|a| {
            let size = section_info.eh_frame.as_ref().map_or(1, |d| d.len() as u64);
            a..(a + size)
        }),
        eh_frame: section_info.eh_frame.clone(),
        eh_frame_hdr_svma: None, // Mach-O doesn't have .eh_frame_hdr
        eh_frame_hdr: None,
        debug_frame: None,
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

    #[test]
    fn test_dyld_all_image_infos_struct_size() {
        // Verify the struct size matches expected layout
        // DyldAllImageInfos has version, count, info_array pointer, etc.
        let size = std::mem::size_of::<DyldAllImageInfos>();
        // Should be at least 40 bytes (version + count + 5 u64 pointers + bools)
        assert!(size >= 40, "DyldAllImageInfos struct too small: {}", size);
    }

    #[test]
    fn test_dyld_image_info_struct_size() {
        // DyldImageInfo has 3 u64 fields
        let size = std::mem::size_of::<DyldImageInfo>();
        assert_eq!(size, 24, "DyldImageInfo should be 24 bytes (3 x u64)");
    }

    #[test]
    fn test_task_dyld_info_struct_size() {
        // TaskDyldInfo has 2 u64 + 1 i32
        let size = std::mem::size_of::<TaskDyldInfo>();
        // Should be 20 bytes but may be padded
        assert!(size >= 20, "TaskDyldInfo should be at least 20 bytes");
    }

    #[test]
    fn test_get_executable_path_self() {
        // Test getting our own executable path
        // process::id() returns u32 but Unix PIDs are i32; safe for valid PIDs
        let pid = std::process::id() as i32;
        let path = get_executable_path(pid);

        // Should succeed for our own process
        assert!(path.is_some(), "Should get executable path for self");

        let path = path.unwrap();
        assert!(path.exists(), "Executable path should exist");
    }

    #[test]
    fn test_get_executable_path_invalid_pid() {
        // Test with invalid PID
        let path = get_executable_path(-1);
        assert!(path.is_none(), "Invalid PID should return None");
    }

    #[test]
    fn test_dyld_image_info_alignment() {
        // Verify DyldImageInfo is properly aligned for reading from memory
        let align = std::mem::align_of::<DyldImageInfo>();
        assert!(align <= 8, "DyldImageInfo should be 8-byte aligned or less");

        // Verify it's Pod (plain old data)
        let zeroed: DyldImageInfo = bytemuck::Zeroable::zeroed();
        let expected = DyldImageInfo {
            load_address: 0,
            file_path: 0,
            file_mod_date: 0,
        };
        assert_eq!(zeroed, expected);
    }

    #[test]
    fn test_parse_system_dylib() {
        // Try to parse a real system dylib if it exists
        let libsystem = Path::new("/usr/lib/libSystem.B.dylib");
        if libsystem.exists() {
            let file = File::open(libsystem);
            assert!(file.is_ok(), "Should open libSystem.B.dylib");

            if let Ok(file) = file {
                let mmap = unsafe { Mmap::map(&file) };
                assert!(mmap.is_ok(), "Should mmap libSystem.B.dylib");

                if let Ok(mmap) = mmap {
                    let parsed = Mach::parse(&mmap);
                    assert!(parsed.is_ok(), "Should parse libSystem.B.dylib");

                    if let Ok(mach) = parsed {
                        match mach {
                            Mach::Binary(macho) => {
                                assert!(macho.header.cputype != 0);
                            }
                            Mach::Fat(fat) => {
                                // Fat binary - should have multiple arches
                                if let Ok(arches) = fat.arches() {
                                    assert!(!arches.is_empty());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

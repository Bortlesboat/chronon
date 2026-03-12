//! Runtime Search - Find Python runtime address in remote processes and cores.
//!
//! Locates the `PyRuntime` section via /proc/PID/maps (Linux), `mach_vm_region` (macOS),
//! or `link_map` chain (core files).

use std::fs::File;
use std::path::Path;

use crate::debug_log;
use chronon_process::{Error, Result};

/// Find `PyRuntime` address in a live process.
///
/// Platform-specific implementation details are hidden via cfg attributes.
///
/// # Errors
/// Returns an error if the Python runtime section cannot be located in the process.
pub fn get_py_runtime_address(pid: i32) -> Result<usize> {
    debug_log!(
        "PyRuntime search start",
        "get_py_runtime_address: Searching for PyRuntime section for PID {}",
        pid
    );

    #[cfg(target_os = "linux")]
    {
        search_process_maps(pid, "PyRuntime", "python")
    }

    #[cfg(target_os = "macos")]
    {
        let task = pid_to_task(pid)?;
        let candidates = ["libpython", "python", "Python"];

        for candidate in &candidates {
            debug_log!(
                "PyRuntime candidate",
                "get_py_runtime_address: Trying candidate '{}'",
                candidate
            );
            let address = search_process_maps_macos(pid, task, "PyRuntime", candidate)?;
            if address != 0 {
                debug_log!(
                    "PyRuntime found",
                    "get_py_runtime_address: Found PyRuntime at address 0x{:x} in '{}'",
                    address,
                    candidate
                );
                return Ok(address);
            }
        }

        Err(Error::NotPython(format!(
            "Failed to find the PyRuntime section in process {pid}"
        )))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err(Error::RuntimeError(
            "Runtime search not supported on this platform".into(),
        ))
    }
}

/// Find `PyRuntime` address in a core file.
///
/// Core files contain a snapshot of process memory. We find the Python binary
/// via the dynamic linker's `link_map` chain, then parse its ELF sections.
/// # Errors
/// Returns an error if the Python binary cannot be found or the `PyRuntime` section is missing.
#[cfg(target_os = "linux")]
pub fn get_py_runtime_address_from_core(
    core: &chronon_process::process::corefile::CoreFileProcess,
) -> Result<usize> {
    use goblin::elf::Elf;
    use memmap2::Mmap;

    // Try libpython first (shared library builds), then python executable (static builds)
    let python_lib = core
        .find_library("libpython")
        .or_else(|| core.find_library("python"))
        .ok_or_else(|| Error::NotPython("Python binary not found in core file link_map".into()))?;

    let python_path = &python_lib.path;

    let file = File::open(python_path).map_err(|e| {
        Error::OsError(format!(
            "Cannot open Python binary '{}': {}",
            python_path.display(),
            e
        ))
    })?;

    // SAFETY: Memory-mapping a file is safe when:
    // - The file handle is valid (checked by File::open above)
    // - We treat the mapped memory as read-only (Mmap default)
    // - The file is not modified while mapped (Python binary is stable)
    let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
        Error::OsError(format!(
            "Cannot memory map Python binary '{}': {}",
            python_path.display(),
            e
        ))
    })?;

    let elf = Elf::parse(&mmap).map_err(|e| {
        Error::InvalidData(format!(
            "Cannot parse Python binary '{}': {}",
            python_path.display(),
            e
        ))
    })?;

    let section = elf
        .section_headers
        .iter()
        .find(|s| {
            if let Some(name) = elf.shdr_strtab.get_at(s.sh_name) {
                name == "PyRuntime" || name == ".PyRuntime"
            } else {
                false
            }
        })
        .ok_or_else(|| Error::NotPython("PyRuntime section not found in Python binary".into()))?;

    // Compute load_bias: the runtime relocation applied by the dynamic linker.
    // For rendezvous entries: avma_start IS the load bias (l_addr).
    // For NT_FILE entries: derive from the mapping and matched PT_LOAD segment
    // using the same page-aligned matching as the native engine.
    use chronon_process::elf::collect_load_segments;
    use chronon_process::elf::find_load_segment_for_file_offset;
    let load_bias = if python_lib.is_rendezvous {
        python_lib.avma_start
    } else {
        let segments = collect_load_segments(&elf);
        find_load_segment_for_file_offset(&segments, python_lib.file_off_start)
            .map(|seg| {
                python_lib
                    .avma_start
                    .wrapping_sub(python_lib.file_off_start - seg.p_offset)
                    .wrapping_sub(seg.p_vaddr)
            })
            .unwrap_or(0)
    };

    // Formula: runtime_addr = load_bias + section.sh_addr
    // (section.sh_addr is the VMA from ELF, load_bias adjusts for ASLR)
    let runtime_addr = load_bias.wrapping_add(section.sh_addr);

    // 64-bit only target: ELF u64 addresses fit in usize
    Ok(runtime_addr as usize)
}

/// A parsed entry from /proc/PID/maps
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcMapsEntry {
    pub start_addr: usize,
    pub end_addr: usize,
    pub perms: String,
    pub offset: usize,
    pub dev: String,
    pub inode: u64,
    pub path: String,
}

/// Parse /proc/PID/maps content into structured entries.
#[must_use]
#[cfg(target_os = "linux")]
pub fn parse_proc_maps(content: &str) -> Vec<ProcMapsEntry> {
    let mut entries = Vec::new();

    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 6 {
            continue;
        }

        let addr_range = parts[0];
        let mut addr_parts = addr_range.split('-');
        let start_str = addr_parts.next().unwrap_or("");
        let end_str = addr_parts.next().unwrap_or("");

        let Ok(start) = usize::from_str_radix(start_str, 16) else {
            continue;
        };

        let Ok(end) = usize::from_str_radix(end_str, 16) else {
            continue;
        };

        let offset = usize::from_str_radix(parts[2], 16).unwrap_or(0);
        let inode = parts[4].parse().unwrap_or(0);

        entries.push(ProcMapsEntry {
            start_addr: start,
            end_addr: end,
            perms: parts[1].to_string(),
            offset,
            dev: parts[3].to_string(),
            inode,
            path: parts[5].to_string(),
        });
    }

    entries
}

#[cfg(target_os = "linux")]
fn search_process_maps(pid: i32, secname: &str, substr: &str) -> Result<usize> {
    debug_log!(
        "Section search start",
        "search_process_maps: Searching for section '{}' in mappings containing '{}'",
        secname,
        substr
    );

    let maps_file_path = format!("/proc/{pid}/maps");
    let maps_content = std::fs::read_to_string(&maps_file_path).map_err(|e| {
        Error::OsError(format!(
            "Cannot open process memory map file '{maps_file_path}' for PID {pid} section search: {e}"
        ))
    })?;

    for entry in parse_proc_maps(&maps_content) {
        if entry.path.starts_with('[') && entry.path.ends_with(']') {
            continue;
        }

        let filename = entry.path.rsplit('/').next().unwrap_or(&entry.path);

        if filename.contains(substr) {
            let result = search_elf_file(secname, entry.start_addr, Path::new(&entry.path))?;
            if result != 0 {
                debug_log!(
                    "Section found",
                    "search_process_maps: Found section at 0x{:x}",
                    result
                );
                return Ok(result);
            }
        }
    }

    Err(Error::NotPython(format!(
        "Failed to find {secname} section in process {pid}"
    )))
}

#[cfg(target_os = "linux")]
fn search_elf_file(secname: &str, start_address: usize, elf_file: &Path) -> Result<usize> {
    use memmap2::Mmap;

    if start_address == 0 {
        return Ok(0);
    }

    let file = File::open(elf_file).map_err(|e| {
        Error::OsError(format!(
            "Cannot open ELF file '{}': {}",
            elf_file.display(),
            e
        ))
    })?;

    // SAFETY: Memory-mapping a file is safe when:
    // - The file handle is valid (checked by File::open above)
    // - We treat the mapped memory as read-only (Mmap default)
    // - The file is not modified while mapped (ELF binaries are stable during profiling)
    let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
        Error::OsError(format!(
            "Cannot memory map ELF file '{}': {}",
            elf_file.display(),
            e
        ))
    })?;

    find_section_in_elf(&mmap, secname, start_address, elf_file)
}

/// Find a section's runtime address in ELF data.
///
/// # Errors
/// Returns an error if the ELF cannot be parsed or has no `PT_LOAD` segment.
#[cfg(target_os = "linux")]
pub fn find_section_in_elf(
    data: &[u8],
    secname: &str,
    start_address: usize,
    elf_file: &Path,
) -> Result<usize> {
    use goblin::elf::{program_header::PT_LOAD, Elf};

    let elf = Elf::parse(data).map_err(|e| {
        Error::InvalidData(format!(
            "Failed to parse ELF file '{}': {}",
            elf_file.display(),
            e
        ))
    })?;

    let section = elf.section_headers.iter().find(|shdr| {
        if let Some(name) = elf.shdr_strtab.get_at(shdr.sh_name) {
            let name_trimmed = name.strip_prefix('.').unwrap_or(name);
            name_trimmed == secname
        } else {
            false
        }
    });

    let Some(section) = section else {
        return Ok(0);
    };

    let Some(load_segment) = elf
        .program_headers
        .iter()
        .find(|phdr| phdr.p_type == PT_LOAD)
    else {
        return Err(Error::InvalidData(format!(
            "No PT_LOAD segment found in ELF file '{}'",
            elf_file.display()
        )));
    };

    let elf_load_addr = load_segment.p_vaddr - (load_segment.p_vaddr % load_segment.p_align);
    // 64-bit only target: ELF u64 addresses fit in usize
    let result = start_address + section.sh_addr as usize - elf_load_addr as usize;

    Ok(result)
}

#[cfg(target_os = "macos")]
fn pid_to_task(pid: i32) -> Result<u32> {
    use mach2::kern_return::KERN_SUCCESS;
    use mach2::port::mach_port_t;
    use mach2::traps::{mach_task_self, task_for_pid};

    let mut task: mach_port_t = 0;
    // SAFETY: task_for_pid is a Mach system call that:
    // - Takes our own task port (mach_task_self() is always valid)
    // - Takes a valid PID (verified by caller)
    // - Writes to a valid mutable pointer (&mut task)
    // The kernel validates permissions and returns an error code if unauthorized.
    let result = unsafe { task_for_pid(mach_task_self(), pid, &raw mut task) };
    if result != KERN_SUCCESS {
        return Err(Error::PermissionDenied(format!(
            "Cannot get task port for PID {pid} (kern_return_t: {result}). \
             This typically requires running as root or having the \
             'com.apple.system-task-ports' entitlement."
        )));
    }
    Ok(task)
}

#[cfg(target_os = "macos")]
fn search_process_maps_macos(pid: i32, task: u32, secname: &str, substr: &str) -> Result<usize> {
    use libc::{proc_regionfilename, MAXPATHLEN};
    use mach2::kern_return::KERN_SUCCESS;
    use mach2::vm::mach_vm_read_overwrite;
    use mach2::vm::mach_vm_region;
    use mach2::vm_prot::VM_PROT_READ;
    use mach2::vm_region::vm_region_basic_info_data_64_t;
    use mach2::vm_types::mach_vm_size_t;

    const VM_REGION_BASIC_INFO_64: i32 = 9;

    let mut address: u64 = 0;
    let mut size: u64 = 0;
    // Struct size fits in u32 as required by Mach API
    let mut count: u32 = std::mem::size_of::<vm_region_basic_info_data_64_t>() as u32;
    // SAFETY: vm_region_basic_info_data_64_t is a repr(C) struct of primitive types.
    // Zero-initialization is valid, and mach_vm_region will overwrite it.
    let mut region_info: vm_region_basic_info_data_64_t = unsafe { std::mem::zeroed() };
    let mut object_name: u32 = 0;
    let mut map_filename = vec![0u8; MAXPATHLEN as usize + 1];

    loop {
        // SAFETY: mach_vm_region is a Mach system call that:
        // - task is a valid task port obtained from task_for_pid
        // - address/size are valid mutable pointers for output
        // - region_info points to a zeroed vm_region_basic_info_data_64_t
        // - count is initialized to the struct size
        // - object_name is a valid mutable pointer for output
        let kr = unsafe {
            mach_vm_region(
                task,
                &raw mut address,
                &raw mut size,
                VM_REGION_BASIC_INFO_64,
                (&raw mut region_info).cast::<i32>(),
                &raw mut count,
                &raw mut object_name,
            )
        };

        if kr != KERN_SUCCESS {
            break;
        }

        // Skip non-readable regions
        if (region_info.protection & VM_PROT_READ) == 0 {
            address += size;
            continue;
        }

        // SAFETY: proc_regionfilename is a macOS system call that:
        // - pid is a valid process ID
        // - address is a valid memory address within the process
        // - map_filename is a valid buffer of MAXPATHLEN+1 bytes
        // - MAXPATHLEN is the correct buffer size limit
        let path_len = unsafe {
            proc_regionfilename(
                pid,
                address,
                map_filename.as_mut_ptr().cast::<libc::c_void>(),
                MAXPATHLEN as u32,
            )
        };

        if path_len <= 0 {
            address += size;
            continue;
        }
        let path_str = String::from_utf8_lossy(&map_filename[..path_len as usize]);
        let filename = path_str.rsplit('/').next().unwrap_or(&path_str);

        if filename.starts_with(substr) {
            // Validate this region is the actual Mach-O __TEXT base by checking
            // for the MH_MAGIC_64 header. On macOS arm64, dyld may create small
            // branch island/stub pages associated with a library that are NOT the
            // __TEXT segment. Using a stub address as the ASLR base corrupts the
            // slide computation and produces wrong section addresses.
            let mut magic_bytes = [0u8; 4];
            let mut read_size: mach_vm_size_t = 0;
            // SAFETY: mach_vm_read_overwrite reads from the target process into
            // our buffer. task is a valid Mach task port, address is a valid
            // readable address in the target, and magic_bytes is a valid 4-byte buffer.
            let kr = unsafe {
                mach_vm_read_overwrite(
                    task,
                    address,
                    4,
                    magic_bytes.as_mut_ptr() as u64,
                    &raw mut read_size,
                )
            };

            let magic = u32::from_le_bytes(magic_bytes);
            let is_macho_header = kr == KERN_SUCCESS
                && read_size == 4
                && (magic == goblin::mach::header::MH_MAGIC_64
                    || magic == goblin::mach::header::MH_MAGIC);

            if !is_macho_header {
                address += size;
                continue;
            }

            // 64-bit platform: u64 address fits in usize
            let result =
                search_macho_file(secname, Path::new(path_str.as_ref()), address as usize)?;
            if result != 0 {
                return Ok(result);
            }
        }

        address += size;
    }

    Ok(0)
}

#[cfg(target_os = "macos")]
fn search_macho_file(secname: &str, path: &Path, base: usize) -> Result<usize> {
    use goblin::mach::{Mach, MachO};
    use memmap2::Mmap;

    let file = File::open(path).map_err(|e| {
        Error::OsError(format!(
            "Cannot open binary file '{}' for section '{}' search: {}",
            path.display(),
            secname,
            e
        ))
    })?;

    // SAFETY: Memory-mapping a file is safe when:
    // - The file handle is valid (checked by File::open above)
    // - We treat the mapped memory as read-only (Mmap default)
    // - The file is not modified while mapped (binaries are stable during profiling)
    let mmap = unsafe { Mmap::map(&file) }.map_err(|e| {
        Error::OsError(format!(
            "Cannot memory map binary file '{}': {}",
            path.display(),
            e
        ))
    })?;

    let mach = Mach::parse(&mmap).map_err(|e| {
        Error::InvalidData(format!(
            "Failed to parse Mach-O file '{}': {}",
            path.display(),
            e
        ))
    })?;

    match mach {
        Mach::Binary(macho) => Ok(find_section_in_macho(secname, base, &macho)),
        Mach::Fat(fat) => {
            // For fat binaries, find the slice matching the current architecture
            #[cfg(target_arch = "x86_64")]
            let target_arch = goblin::mach::cputype::CPU_TYPE_X86_64;
            #[cfg(target_arch = "aarch64")]
            let target_arch = goblin::mach::cputype::CPU_TYPE_ARM64;

            for arch in fat.iter_arches() {
                let arch = arch.map_err(|e| {
                    Error::InvalidData(format!(
                        "Failed to iterate fat arches in '{}': {}",
                        path.display(),
                        e
                    ))
                })?;

                if arch.cputype() == target_arch {
                    let slice_start = arch.offset as usize;
                    let slice_end = (arch.offset + arch.size) as usize;
                    if slice_end > mmap.len() {
                        return Err(Error::InvalidData(format!(
                            "Fat binary slice out of bounds in '{}'",
                            path.display()
                        )));
                    }
                    let data = &mmap[slice_start..slice_end];
                    let macho = MachO::parse(data, 0).map_err(|e| {
                        Error::InvalidData(format!(
                            "Failed to parse Mach-O slice in '{}': {}",
                            path.display(),
                            e
                        ))
                    })?;
                    return Ok(find_section_in_macho(secname, base, &macho));
                }
            }
            Err(Error::InvalidData(format!(
                "No matching architecture found in fat binary '{}'",
                path.display()
            )))
        }
    }
}

#[cfg(target_os = "macos")]
// 64-bit platform: Mach-O u64 addresses fit in usize
fn find_section_in_macho(secname: &str, base: usize, macho: &goblin::mach::MachO) -> usize {
    let first_segment_vmaddr = macho
        .segments
        .iter()
        .find(|seg| seg.filesize > 0)
        .map_or(0, |seg| seg.vmaddr as usize);

    for segment in &macho.segments {
        if let Ok(sections) = segment.sections() {
            for (section, _data) in sections {
                if let Ok(name) = section.name() {
                    if name == secname {
                        // Compute actual address accounting for ASLR slide
                        return base + section.addr as usize - first_segment_vmaddr;
                    }
                }
            }
        }
    }

    0
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;

    #[test]
    fn test_parse_proc_maps_single_entry() {
        let content = "7f1234567000-7f1234568000 r-xp 00001000 08:01 123456 /usr/bin/python3.12";
        let entries = parse_proc_maps(content);

        let expected = vec![ProcMapsEntry {
            start_addr: 0x7f12_3456_7000,
            end_addr: 0x7f12_3456_8000,
            perms: "r-xp".to_string(),
            offset: 0x1000,
            dev: "08:01".to_string(),
            inode: 123_456,
            path: "/usr/bin/python3.12".to_string(),
        }];
        assert_eq!(entries, expected);
    }

    #[test]
    fn test_parse_proc_maps_multiple_entries() {
        let content = "\
560000000000-560000001000 r--p 00000000 08:01 1234 /usr/bin/python3
560000001000-560000100000 r-xp 00001000 08:01 1234 /usr/bin/python3
7f0000000000-7f0000001000 r--p 00000000 08:01 5678 /usr/lib/libpython3.so
7fffffff0000-7ffffffff000 r-xp 00000000 00:00 0 [vdso]
";
        let entries = parse_proc_maps(content);

        let expected = vec![
            ProcMapsEntry {
                start_addr: 0x5600_0000_0000,
                end_addr: 0x5600_0000_1000,
                perms: "r--p".to_string(),
                offset: 0,
                dev: "08:01".to_string(),
                inode: 1234,
                path: "/usr/bin/python3".to_string(),
            },
            ProcMapsEntry {
                start_addr: 0x5600_0000_1000,
                end_addr: 0x5600_0010_0000,
                perms: "r-xp".to_string(),
                offset: 0x1000,
                dev: "08:01".to_string(),
                inode: 1234,
                path: "/usr/bin/python3".to_string(),
            },
            ProcMapsEntry {
                start_addr: 0x7f00_0000_0000,
                end_addr: 0x7f00_0000_1000,
                perms: "r--p".to_string(),
                offset: 0,
                dev: "08:01".to_string(),
                inode: 5678,
                path: "/usr/lib/libpython3.so".to_string(),
            },
            ProcMapsEntry {
                start_addr: 0x7fff_ffff_0000,
                end_addr: 0x7fff_ffff_f000,
                perms: "r-xp".to_string(),
                offset: 0,
                dev: "00:00".to_string(),
                inode: 0,
                path: "[vdso]".to_string(),
            },
        ];
        assert_eq!(entries, expected);
    }

    /// /proc/maps from dynamically-linked Python with libpython.so
    /// This is the typical system Python layout where `PyRuntime` is in libpython
    const REAL_PROC_MAPS_WITH_LIBPYTHON: &str = r"aaaaba2c0000-aaaaba2c1000 r-xp 00000000 00:25 60686                      /usr/bin/python3
aaaaba2df000-aaaaba2e0000 r--p 0000f000 00:25 60686                      /usr/bin/python3
aaaaba2e0000-aaaaba2e1000 rw-p 00010000 00:25 60686                      /usr/bin/python3
aaaadf55a000-aaaadf72d000 rw-p 00000000 00:00 0                          [heap]
ffff7f2e0000-ffff7f449000 r-xp 00000000 00:25 127114                     /usr/lib/libsqlite3.so.3
ffff7f449000-ffff7f45c000 ---p 00169000 00:25 127114                     /usr/lib/libsqlite3.so.3
ffff7f45c000-ffff7f460000 r--p 0016c000 00:25 127114                     /usr/lib/libsqlite3.so.3
ffff7f460000-ffff7f465000 rw-p 00170000 00:25 127114                     /usr/lib/libsqlite3.so.3
ffff7f7a0000-ffff7fd40000 r-xp 00000000 00:25 117219                     /usr/lib/libcrypto.so.3
ffff7fd40000-ffff7fdc0000 r--p 005a0000 00:25 117219                     /usr/lib/libcrypto.so.3
ffff7fdc0000-ffff7fdc2000 rw-p 00620000 00:25 117219                     /usr/lib/libcrypto.so.3
ffff803f0000-ffff805a0000 r-xp 00000000 00:25 6716                       /usr/lib/libc.so.6
ffff805a0000-ffff805ad000 ---p 001b0000 00:25 6716                       /usr/lib/libc.so.6
ffff805ad000-ffff805b0000 r--p 001bd000 00:25 6716                       /usr/lib/libc.so.6
ffff805b0000-ffff805b2000 rw-p 001c0000 00:25 6716                       /usr/lib/libc.so.6
ffff805c0000-ffff80afb000 r-xp 00000000 00:25 60958                      /usr/lib/libpython3.so.1.0
ffff80afb000-ffff80b0f000 ---p 0053b000 00:25 60958                      /usr/lib/libpython3.so.1.0
ffff80b0f000-ffff80b60000 r--p 0053f000 00:25 60958                      /usr/lib/libpython3.so.1.0
ffff80b60000-ffff80bdf000 rw-p 00590000 00:25 60958                      /usr/lib/libpython3.so.1.0
ffff80c5a000-ffff80c85000 r-xp 00000000 00:25 6258                       /usr/lib/ld-linux-aarch64.so.1
ffff80c92000-ffff80c96000 r--p 00000000 00:00 0                          [vvar]
ffff80c96000-ffff80c98000 r-xp 00000000 00:00 0                          [vdso]
ffff80c98000-ffff80c9a000 r--p 0002e000 00:25 6258                       /usr/lib/ld-linux-aarch64.so.1
ffffcd74f000-ffffcd770000 rw-p 00000000 00:00 0                          [stack]
";

    #[test]
    fn test_parse_real_proc_maps_python313() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_LIBPYTHON);

        // Should have all non-empty entries
        assert!(
            entries.len() >= 20,
            "Expected at least 20 entries, got {}",
            entries.len()
        );

        // Find Python executable entries
        let python_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.path.contains("python3") && !e.path.contains(".so"))
            .collect();
        assert!(!python_entries.is_empty(), "Should find python executable");

        // First python entry should be r-xp (executable)
        assert!(
            python_entries[0].perms.contains('x'),
            "First python entry should be executable"
        );

        // Find libpython entries
        let libpython_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.path.contains("libpython"))
            .collect();
        assert!(!libpython_entries.is_empty(), "Should find libpython");

        // libpython should have multiple mappings (r-x, ---, r--, rw-)
        assert!(
            libpython_entries.len() >= 3,
            "libpython should have multiple mappings"
        );

        // Find libc
        let libc_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.path.contains("libc.so"))
            .collect();
        assert!(!libc_entries.is_empty(), "Should find libc");
    }

    #[test]
    fn test_parse_real_proc_maps_address_ranges() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_LIBPYTHON);

        for entry in &entries {
            // All entries should have valid address ranges
            assert!(
                entry.start_addr < entry.end_addr,
                "Invalid range for {}: 0x{:x} >= 0x{:x}",
                entry.path,
                entry.start_addr,
                entry.end_addr
            );

            // Non-anonymous entries should have positive size
            if !entry.path.starts_with('[') {
                let size = entry.end_addr - entry.start_addr;
                assert!(size > 0, "Entry {} should have positive size", entry.path);
            }
        }
    }

    #[test]
    fn test_parse_real_proc_maps_skip_special_mappings() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_LIBPYTHON);

        // Filter out special mappings for search
        let searchable: Vec<_> = entries
            .iter()
            .filter(|e| !e.path.starts_with('[') || !e.path.ends_with(']'))
            .collect();

        // Should have filtered out [heap], [stack], [vdso], [vvar]
        let special_count = entries
            .iter()
            .filter(|e| e.path.starts_with('[') && e.path.ends_with(']'))
            .count();
        assert!(
            special_count >= 3,
            "Should have at least 3 special mappings"
        );

        // Searchable entries should be fewer
        assert!(searchable.len() < entries.len());
    }

    #[test]
    fn test_libpython_base_address_detection() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_LIBPYTHON);

        // Find the first (lowest address) libpython mapping - this is the base
        let libpython_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.path.contains("libpython3.so"))
            .collect();

        assert!(!libpython_entries.is_empty());

        // The first r-xp mapping should be the base address for ASLR calculation
        let base_entry = libpython_entries
            .iter()
            .find(|e| e.perms.contains('x'))
            .expect("Should have executable mapping");

        // Base address should be page-aligned (typically 0x10000 or 0x1000)
        assert!(
            base_entry.start_addr % 0x1000 == 0,
            "Base address 0x{:x} should be page-aligned",
            base_entry.start_addr
        );

        // Verify it's the lowest address for libpython
        for e in &libpython_entries {
            assert!(
                e.start_addr >= base_entry.start_addr,
                "Found libpython mapping at lower address"
            );
        }
    }

    #[test]
    fn test_shared_object_multiple_mappings() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_LIBPYTHON);

        // Group entries by path
        let mut by_path: std::collections::HashMap<&str, Vec<&ProcMapsEntry>> =
            std::collections::HashMap::new();

        for entry in &entries {
            by_path.entry(&entry.path).or_default().push(entry);
        }

        // Each shared object typically has 3-4 mappings:
        // 1. r-xp (code)
        // 2. ---p (guard page, optional)
        // 3. r--p (read-only data)
        // 4. rw-p (read-write data)

        // Check libpython has expected mapping types
        if let Some(libpython) = by_path.get("/usr/lib/libpython3.so.1.0") {
            let perms: Vec<_> = libpython.iter().map(|e| e.perms.as_str()).collect();
            assert!(
                perms.iter().any(|p| p.contains('x')),
                "Should have executable mapping"
            );
            assert!(
                perms.iter().any(|p| p == &"r--p"),
                "Should have read-only mapping"
            );
            assert!(
                perms.iter().any(|p| p == &"rw-p"),
                "Should have read-write mapping"
            );
        }
    }

    #[test]
    fn test_search_finds_libpython_before_executable() {
        // When searching for "python", the search should iterate through
        // mappings in order. In this case, the executable comes first,
        // but PyRuntime is in libpython.
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_LIBPYTHON);

        let mut found_order = Vec::new();
        for entry in &entries {
            if entry.path.starts_with('[') && entry.path.ends_with(']') {
                continue;
            }
            let filename = entry.path.rsplit('/').next().unwrap_or(&entry.path);
            if filename.contains("python") && !found_order.contains(&entry.path) {
                found_order.push(entry.path.clone());
            }
        }

        // The search should check python executable first (returns 0, no PyRuntime)
        // then libpython (returns the address)
        assert!(found_order.len() >= 2);

        // In this map, python3 executable appears before libpython
        assert!(found_order[0].contains("/usr/bin/python"));
        assert!(found_order[1].contains("libpython"));
    }

    #[test]
    fn test_aslr_calculation_concept() {
        // When a shared library is loaded, ASLR randomizes the base address.
        // The formula is: runtime_addr = base_addr + (section.sh_addr - elf_load_addr)
        //
        // For libpython3.so.1.0:
        // - .PyRuntime section: VirtAddr=0x5d99c0, FileOffset=0x5c99c0
        // - First PT_LOAD: VirtAddr=0x0, Align=0x10000
        // - elf_load_addr = 0 - (0 % 0x10000) = 0
        //
        // If libpython is loaded at 0xffff805c0000:
        // - PyRuntime runtime addr = 0xffff805c0000 + (0x5d99c0 - 0) = 0xffff80b999c0

        let section_vaddr: usize = 0x005d_99c0;
        let first_load_vaddr: usize = 0x0;
        let first_load_align: usize = 0x10000;
        let base_addr: usize = 0xffff_805c_0000;

        // This is the ASLR calculation from find_section_in_elf
        let elf_load_addr = first_load_vaddr - (first_load_vaddr % first_load_align);
        let runtime_addr = base_addr + section_vaddr - elf_load_addr;

        assert_eq!(elf_load_addr, 0);
        assert_eq!(runtime_addr, 0xffff_80b9_99c0);
    }

    #[test]
    fn test_aslr_calculation_with_nonzero_base() {
        // Test case where first PT_LOAD has non-zero vaddr
        // This happens in PIE executables

        let section_vaddr: usize = 0x1234;
        let first_load_vaddr: usize = 0x1000;
        let first_load_align: usize = 0x1000;
        let base_addr: usize = 0x5555_5555_0000;

        let elf_load_addr = first_load_vaddr - (first_load_vaddr % first_load_align);
        let runtime_addr = base_addr + section_vaddr - elf_load_addr;

        // elf_load_addr = 0x1000 - (0x1000 % 0x1000) = 0x1000
        // runtime_addr = 0x555555550000 + 0x1234 - 0x1000 = 0x555555550234
        assert_eq!(elf_load_addr, 0x1000);
        assert_eq!(runtime_addr, 0x5555_5555_0234);
    }

    /// Real /proc/maps from statically-linked Python (no libpython.so)
    /// `PyRuntime` is in the python binary itself
    /// Paths sanitized to /opt/python for testing
    const REAL_PROC_MAPS_STATIC_PYTHON: &str = r"aaaaba520000-aaaabaa9d000 r-xp 00000000 00:25 176726                     /opt/python/bin/python
aaaabaaa4000-aaaabab00000 r--p 00584000 00:25 176726                     /opt/python/bin/python
aaaabab00000-aaaabab96000 rw-p 005e0000 00:25 176726                     /opt/python/bin/python
aaaabab96000-aaaabac08000 rw-p 00000000 00:00 0
aaaac4eb5000-aaaac5019000 rw-p 00000000 00:00 0                          [heap]
ffffb8714000-ffffb8976000 rw-p 00000000 00:00 0
ffffb89d0000-ffffb8b80000 r-xp 00000000 00:25 6716                       /usr/lib/libc.so.6
ffffb8b80000-ffffb8b8d000 ---p 001b0000 00:25 6716                       /usr/lib/libc.so.6
ffffb8b8d000-ffffb8b90000 r--p 001bd000 00:25 6716                       /usr/lib/libc.so.6
ffffb8b90000-ffffb8b92000 rw-p 001c0000 00:25 6716                       /usr/lib/libc.so.6
ffffb8ba0000-ffffb8c42000 r-xp 00000000 00:25 7016                       /usr/lib/libm.so.6
ffffb8c70000-ffffb8c9b000 r-xp 00000000 00:25 6258                       /usr/lib/ld-linux-aarch64.so.1
ffffb8ca8000-ffffb8cac000 r--p 00000000 00:00 0                          [vvar]
ffffb8cac000-ffffb8cae000 r-xp 00000000 00:00 0                          [vdso]
ffffcf4d8000-ffffcf4f9000 rw-p 00000000 00:00 0                          [stack]
";

    #[test]
    fn test_parse_static_python_proc_maps() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_STATIC_PYTHON);

        // Should parse all entries
        assert!(
            entries.len() >= 10,
            "Expected at least 10 entries, got {}",
            entries.len()
        );

        // Find Python executable entries - should be the main python binary
        let python_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.path.ends_with("/bin/python"))
            .collect();
        assert!(
            !python_entries.is_empty(),
            "Should find statically-linked python"
        );

        // Python executable should have multiple mappings
        assert!(
            python_entries.len() >= 3,
            "Python should have r-xp, r--p, rw-p mappings"
        );

        // NO libpython.so in static build
        let libpython_entries: Vec<_> = entries
            .iter()
            .filter(|e| e.path.contains("libpython"))
            .collect();
        assert!(
            libpython_entries.is_empty(),
            "Static build should NOT have libpython.so"
        );
    }

    #[test]
    fn test_static_python_pyruntime_location() {
        // In statically-linked Python 3.15:
        // .PyRuntime section: VirtAddr=0x621a58
        // First PT_LOAD: VirtAddr=0x0 (typically for static builds)
        //
        // From /proc/maps, python is loaded at 0xaaaaba520000
        // Runtime PyRuntime addr = 0xaaaaba520000 + 0x621a58 = 0xaaaabab41a58

        let section_vaddr: usize = 0x0062_1a58;
        let first_load_vaddr: usize = 0x0;
        let first_load_align: usize = 0x10000;
        let base_addr: usize = 0xaaaa_ba52_0000;

        let elf_load_addr = first_load_vaddr - (first_load_vaddr % first_load_align);
        let runtime_addr = base_addr + section_vaddr - elf_load_addr;

        assert_eq!(elf_load_addr, 0);
        assert_eq!(runtime_addr, 0xaaaa_bab4_1a58);

        // Verify this falls within the rw-p mapping where data sections live
        // rw-p mapping: aaaabab00000-aaaabab96000
        let rw_start: usize = 0xaaaa_bab0_0000;
        let rw_end: usize = 0xaaaa_bab9_6000;
        assert!(
            runtime_addr >= rw_start && runtime_addr < rw_end,
            "PyRuntime 0x{runtime_addr:x} should be in rw-p segment [0x{rw_start:x}, 0x{rw_end:x})",
        );
    }

    /// Real /proc/maps from statically-linked Python with many extension modules loaded
    /// Paths sanitized to /opt/python for testing
    const REAL_PROC_MAPS_WITH_EXTENSIONS: &str = r"aaaacbe50000-aaaacc3cd000 r-xp 00000000 00:25 176726                     /opt/python/bin/python
aaaacc3d4000-aaaacc430000 r--p 00584000 00:25 176726                     /opt/python/bin/python
aaaacc430000-aaaacc4c6000 rw-p 005e0000 00:25 176726                     /opt/python/bin/python
aaaacc4c6000-aaaacc538000 rw-p 00000000 00:00 0
aaaaf1769000-aaaaf1c48000 rw-p 00000000 00:00 0                          [heap]
ffffbaa10000-ffffbaa13000 r-xp 00000000 00:25 176363                     /opt/python/lib/python/grp.cpython-3XX-aarch64-linux-gnu.so
ffffbaa13000-ffffbaa2f000 ---p 00003000 00:25 176363                     /opt/python/lib/python/grp.cpython-3XX-aarch64-linux-gnu.so
ffffbaa2f000-ffffbaa30000 r--p 0000f000 00:25 176363                     /opt/python/lib/python/grp.cpython-3XX-aarch64-linux-gnu.so
ffffbaa30000-ffffbaa31000 rw-p 00010000 00:25 176363                     /opt/python/lib/python/grp.cpython-3XX-aarch64-linux-gnu.so
ffffbaa40000-ffffbaa45000 r-xp 00000000 00:25 176407                     /opt/python/lib/python/fcntl.cpython-3XX-aarch64-linux-gnu.so
ffffbaa45000-ffffbaa5f000 ---p 00005000 00:25 176407                     /opt/python/lib/python/fcntl.cpython-3XX-aarch64-linux-gnu.so
ffffbaa5f000-ffffbaa60000 r--p 0000f000 00:25 176407                     /opt/python/lib/python/fcntl.cpython-3XX-aarch64-linux-gnu.so
ffffbaa60000-ffffbaa61000 rw-p 00010000 00:25 176407                     /opt/python/lib/python/fcntl.cpython-3XX-aarch64-linux-gnu.so
ffffbaa70000-ffffbaa76000 r-xp 00000000 00:25 176351                     /opt/python/lib/python/termios.cpython-3XX-aarch64-linux-gnu.so
ffffbaa76000-ffffbaa8f000 ---p 00006000 00:25 176351                     /opt/python/lib/python/termios.cpython-3XX-aarch64-linux-gnu.so
ffffbaa8f000-ffffbaa90000 r--p 0000f000 00:25 176351                     /opt/python/lib/python/termios.cpython-3XX-aarch64-linux-gnu.so
ffffbaa90000-ffffbaa92000 rw-p 00010000 00:25 176351                     /opt/python/lib/python/termios.cpython-3XX-aarch64-linux-gnu.so
ffffbaaa0000-ffffbaaac000 r-xp 00000000 00:25 176546                     /opt/python/lib/python/_struct.cpython-3XX-aarch64-linux-gnu.so
ffffbaaac000-ffffbaabf000 ---p 0000c000 00:25 176546                     /opt/python/lib/python/_struct.cpython-3XX-aarch64-linux-gnu.so
ffffbaabf000-ffffbaac0000 r--p 0000f000 00:25 176546                     /opt/python/lib/python/_struct.cpython-3XX-aarch64-linux-gnu.so
ffffbaac0000-ffffbaac1000 rw-p 00010000 00:25 176546                     /opt/python/lib/python/_struct.cpython-3XX-aarch64-linux-gnu.so
ffffbaad0000-ffffbaad7000 r-xp 00000000 00:25 176495                     /opt/python/lib/python/select.cpython-3XX-aarch64-linux-gnu.so
ffffbaad7000-ffffbaaef000 ---p 00007000 00:25 176495                     /opt/python/lib/python/select.cpython-3XX-aarch64-linux-gnu.so
ffffbaaef000-ffffbaaf0000 r--p 0000f000 00:25 176495                     /opt/python/lib/python/select.cpython-3XX-aarch64-linux-gnu.so
ffffbaaf0000-ffffbaaf1000 rw-p 00010000 00:25 176495                     /opt/python/lib/python/select.cpython-3XX-aarch64-linux-gnu.so
ffffbab00000-ffffbad00000 rw-p 00000000 00:00 0
ffffbad00000-ffffbadb5000 r-xp 00000000 00:25 176582                     /opt/python/lib/python/unicodedata.cpython-3XX-aarch64-linux-gnu.so
ffffbadb5000-ffffbadcf000 ---p 000b5000 00:25 176582                     /opt/python/lib/python/unicodedata.cpython-3XX-aarch64-linux-gnu.so
ffffbadcf000-ffffbadd0000 r--p 000bf000 00:25 176582                     /opt/python/lib/python/unicodedata.cpython-3XX-aarch64-linux-gnu.so
ffffbadd0000-ffffbadd1000 rw-p 000c0000 00:25 176582                     /opt/python/lib/python/unicodedata.cpython-3XX-aarch64-linux-gnu.so
ffffbade0000-ffffbafe0000 rw-p 00000000 00:00 0
ffffbafe0000-ffffbb055000 r-xp 00000000 00:25 123850                     /usr/lib/libncursesw.so.6.5
ffffbb055000-ffffbb06b000 ---p 00075000 00:25 123850                     /usr/lib/libncursesw.so.6.5
ffffbb06b000-ffffbb070000 r--p 0007b000 00:25 123850                     /usr/lib/libncursesw.so.6.5
ffffbb070000-ffffbb071000 rw-p 00080000 00:25 123850                     /usr/lib/libncursesw.so.6.5
ffffbb080000-ffffbb0d8000 r-xp 00000000 00:25 126659                     /usr/lib/libreadline.so.8.3
ffffbb0d8000-ffffbb0ed000 ---p 00058000 00:25 126659                     /usr/lib/libreadline.so.8.3
ffffbb0ed000-ffffbb0f0000 r--p 0005d000 00:25 126659                     /usr/lib/libreadline.so.8.3
ffffbb0f0000-ffffbb0f6000 rw-p 00060000 00:25 126659                     /usr/lib/libreadline.so.8.3
ffffbb0f6000-ffffbb0f7000 rw-p 00000000 00:00 0
ffffbb100000-ffffbb108000 r-xp 00000000 00:25 176465                     /opt/python/lib/python/readline.cpython-3XX-aarch64-linux-gnu.so
ffffbb108000-ffffbb11f000 ---p 00008000 00:25 176465                     /opt/python/lib/python/readline.cpython-3XX-aarch64-linux-gnu.so
ffffbb11f000-ffffbb120000 r--p 0000f000 00:25 176465                     /opt/python/lib/python/readline.cpython-3XX-aarch64-linux-gnu.so
ffffbb120000-ffffbb121000 rw-p 00010000 00:25 176465                     /opt/python/lib/python/readline.cpython-3XX-aarch64-linux-gnu.so
ffffbb124000-ffffbb386000 rw-p 00000000 00:00 0
ffffbb386000-ffffbb3e0000 r--p 00000000 00:25 7337                       /usr/lib/locale/C.utf8/LC_CTYPE
ffffbb3e0000-ffffbb590000 r-xp 00000000 00:25 6716                       /usr/lib/libc.so.6
ffffbb590000-ffffbb59d000 ---p 001b0000 00:25 6716                       /usr/lib/libc.so.6
ffffbb59d000-ffffbb5a0000 r--p 001bd000 00:25 6716                       /usr/lib/libc.so.6
ffffbb5a0000-ffffbb5a2000 rw-p 001c0000 00:25 6716                       /usr/lib/libc.so.6
ffffbb5a2000-ffffbb5a9000 rw-p 00000000 00:00 0
ffffbb5b0000-ffffbb652000 r-xp 00000000 00:25 7016                       /usr/lib/libm.so.6
ffffbb652000-ffffbb66f000 ---p 000a2000 00:25 7016                       /usr/lib/libm.so.6
ffffbb66f000-ffffbb670000 r--p 000af000 00:25 7016                       /usr/lib/libm.so.6
ffffbb670000-ffffbb671000 rw-p 000b0000 00:25 7016                       /usr/lib/libm.so.6
ffffbb681000-ffffbb6ac000 r-xp 00000000 00:25 6258                       /usr/lib/ld-linux-aarch64.so.1
ffffbb6ac000-ffffbb6b0000 rw-p 00000000 00:00 0
ffffbb6b3000-ffffbb6b8000 rw-p 00000000 00:00 0
ffffbb6b8000-ffffbb6b9000 rw-p 00000000 00:00 0
ffffbb6b9000-ffffbb6bd000 r--p 00000000 00:00 0                          [vvar]
ffffbb6bd000-ffffbb6bf000 r-xp 00000000 00:00 0                          [vdso]
ffffbb6bf000-ffffbb6c1000 r--p 0002e000 00:25 6258                       /usr/lib/ld-linux-aarch64.so.1
ffffbb6c1000-ffffbb6c2000 rw-p 00030000 00:25 6258                       /usr/lib/ld-linux-aarch64.so.1
ffffbb6c2000-ffffbb6c3000 rw-p 00000000 00:00 0
fffff0103000-fffff0124000 rw-p 00000000 00:00 0                          [stack]
";

    #[test]
    fn test_parse_proc_maps_with_extension_modules() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_EXTENSIONS);

        // Should have many entries (50+)
        assert!(
            entries.len() >= 40,
            "Expected at least 40 entries, got {}",
            entries.len()
        );

        // Find Python executable
        let python_exe: Vec<_> = entries
            .iter()
            .filter(|e| e.path.ends_with("/bin/python"))
            .collect();
        assert!(!python_exe.is_empty(), "Should find python executable");

        // Python executable should have r-xp, r--p, rw-p mappings
        let perms: Vec<_> = python_exe.iter().map(|e| e.perms.as_str()).collect();
        assert!(
            perms.iter().any(|p| p.contains('x')),
            "Python should have executable mapping"
        );
    }

    #[test]
    fn test_extension_module_base_addresses() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_EXTENSIONS);

        // Group by module path
        let mut modules: std::collections::HashMap<&str, Vec<&ProcMapsEntry>> =
            std::collections::HashMap::new();

        for entry in &entries {
            if entry.path.contains(".cpython-")
                && std::path::Path::new(&entry.path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("so"))
            {
                modules.entry(&entry.path).or_default().push(entry);
            }
        }

        // Each extension module should have:
        // - At least one r-xp mapping (executable code)
        // - Multiple mappings total (r-xp, ---p, r--p, rw-p)
        for (path, mappings) in &modules {
            assert!(
                mappings.len() >= 2,
                "Module {} should have multiple mappings, got {}",
                path,
                mappings.len()
            );

            let has_exec = mappings.iter().any(|m| m.perms.contains('x'));
            assert!(has_exec, "Module {path} should have executable mapping");

            // Base address is the lowest address with r-xp
            let base = mappings
                .iter()
                .filter(|m| m.perms.contains('x'))
                .map(|m| m.start_addr)
                .min()
                .unwrap();

            // Base should be page-aligned
            assert!(
                base % 0x1000 == 0,
                "Base address 0x{base:x} for {path} should be page-aligned",
            );
        }
    }

    #[test]
    fn test_extension_module_mapping_types() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_EXTENSIONS);

        // Check that each extension module has the expected mapping pattern:
        // 1. r-xp - executable code
        // 2. ---p - guard page (inaccessible)
        // 3. r--p - read-only data
        // 4. rw-p - read-write data

        let select_module: Vec<_> = entries
            .iter()
            .filter(|e| e.path.contains("select.cpython"))
            .collect();

        assert!(!select_module.is_empty(), "Should find select module");

        let perms: Vec<_> = select_module.iter().map(|e| e.perms.as_str()).collect();

        // Should have all mapping types
        assert!(
            perms.iter().any(|p| p == &"r-xp"),
            "Should have r-xp mapping"
        );
        assert!(
            perms.iter().any(|p| p == &"---p"),
            "Should have ---p guard page"
        );
        assert!(
            perms.iter().any(|p| p == &"r--p"),
            "Should have r--p mapping"
        );
        assert!(
            perms.iter().any(|p| p == &"rw-p"),
            "Should have rw-p mapping"
        );
    }

    #[test]
    fn test_extension_modules_in_lib_directory() {
        let entries = parse_proc_maps(REAL_PROC_MAPS_WITH_EXTENSIONS);

        // Extension modules are in /opt/python/lib/python/ in this fixture
        let extension_modules: Vec<_> = entries
            .iter()
            .filter(|e| e.path.contains("/lib/python/") && e.path.contains(".cpython-"))
            .collect();

        assert!(
            !extension_modules.is_empty(),
            "Should find extension modules in lib/python/ directory"
        );

        // All should be .so files
        for module in &extension_modules {
            assert!(
                std::path::Path::new(&module.path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("so")),
                "Extension module should end with .so: {}",
                module.path
            );
        }
    }

    #[test]
    fn test_aslr_calculation_extension_module() {
        // Test ASLR calculation for a small extension module (grp)
        // From the proc maps:
        // ffffbaa10000-ffffbaa13000 r-xp 00000000 /opt/python/lib/python/grp.cpython-3XX-aarch64-linux-gnu.so
        //
        // If we want to find a symbol at file offset 0x1234:
        // Runtime addr = base_addr + (symbol_vaddr - elf_load_addr)

        let base_addr: usize = 0xffff_baa1_0000;
        let symbol_vaddr: usize = 0x1234;
        let elf_load_addr: usize = 0x0; // Typically 0 for shared objects

        let runtime_addr = base_addr + symbol_vaddr - elf_load_addr;

        assert_eq!(runtime_addr, 0xffff_baa1_1234);

        // Verify it's within the r-xp mapping
        let mapping_end: usize = 0xffff_baa1_3000;
        assert!(
            runtime_addr >= base_addr && runtime_addr < mapping_end,
            "Runtime addr should be within executable mapping"
        );
    }
}

//! Runtime Search - Find Python runtime address in remote processes and cores.
//!
//! Locates the `PyRuntime` section via /proc/PID/maps (Linux), `mach_vm_region` (macOS),
//! or `link_map` chain (core files).

use std::fs::File;
use std::path::Path;

use chronon_process::{Error, Result};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use memmap2::Mmap;

/// Dump a comprehensive snapshot of `pid`'s state to debug logs under target
/// `chronon::runtime::search`: process identity, /proc/PID/status, /proc/PID/maps,
/// and full ELF inspection of every mapping whose filename contains `substr`
/// (or the executable itself if none match).
///
/// Safe on a process that has already exited — failed reads emit `<unreadable>`
/// placeholders instead of panicking. The caller owns when this fires.
#[cfg(target_os = "linux")]
pub fn dump_runtime_search_diagnostics(pid: i32, secname: &str, substr: &str) {
    if !tracing::enabled!(target: "chronon::runtime::search", tracing::Level::DEBUG) {
        return;
    }
    let read = |name: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/{name}"))
            .unwrap_or_else(|e| format!("<unreadable: {e}>"))
    };
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
    let maps = read("maps");
    let cmdline = chronon_process::process::linux::command_line(pid)
        .unwrap_or_else(|| read("cmdline").replace('\0', " ").trim().to_string());

    tracing::debug!(
        target: "chronon::runtime::search",
        pid,
        executable = %exe.as_ref().map(|p| p.display().to_string())
            .unwrap_or_else(|e| format!("<unreadable: {e}>")),
        comm = %read("comm").trim(),
        cmdline = %cmdline,
        section = secname, filename_hint = substr,
        "diagnostics: process identity",
    );
    tracing::debug!(target: "chronon::runtime::search", pid,
        "diagnostics: /proc/{pid}/status:\n{}", read("status"));
    tracing::debug!(target: "chronon::runtime::search", pid,
        "diagnostics: /proc/{pid}/maps:\n{maps}");

    // Inspect every python-named mapping (deduped by path); fall back to the
    // executable if no mapping matched the filename hint.
    let mut seen = std::collections::HashSet::new();
    let candidates: Vec<_> = parse_proc_maps(&maps)
        .into_iter()
        .filter(|e| !e.path.starts_with('['))
        .filter(|e| {
            e.path
                .rsplit('/')
                .next()
                .unwrap_or(&e.path)
                .contains(substr)
        })
        .filter(|e| seen.insert(e.path.clone()))
        .map(|e| std::path::PathBuf::from(e.path))
        .collect();
    let to_inspect: Vec<_> = if candidates.is_empty() {
        exe.into_iter().collect()
    } else {
        candidates
    };
    for path in &to_inspect {
        tracing::debug!(target: "chronon::runtime::search", pid,
            "diagnostics: {}", dump_elf_diagnostics(path, secname));
    }
}

/// Format a comprehensive ELF inspection (file size, e_type, build ID, every
/// section, every PT_LOAD/PT_NOTE program header, DT_NEEDED list, and whether
/// `expected_secname` is present) as a multi-line string for tracing.
#[cfg(target_os = "linux")]
pub fn dump_elf_diagnostics(path: &Path, expected_secname: &str) -> String {
    use goblin::elf::program_header::{PT_LOAD, PT_NOTE};
    use std::fmt::Write;

    let mut out = String::new();
    let _ = writeln!(out, "ELF inspection of {}:", path.display());

    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return out + &format!("  open failed: {e}\n"),
    };
    let _ = writeln!(
        out,
        "  file_size: {}",
        file.metadata().map(|m| m.len()).unwrap_or(0)
    );

    // SAFETY: read-only mmap of a regular file we just opened — same pattern
    // as map_file_readonly above.
    let mmap = match unsafe { Mmap::map(&file) } {
        Ok(m) => m,
        Err(e) => return out + &format!("  mmap failed: {e}\n"),
    };
    let elf = match goblin::elf::Elf::parse(&mmap) {
        Ok(e) => e,
        Err(e) => return out + &format!("  ELF parse failed: {e}\n"),
    };

    let _ = writeln!(
        out,
        "  e_type: {:?} e_machine: {:?} entry: 0x{:x} pie: {}",
        elf.header.e_type, elf.header.e_machine, elf.entry, elf.is_lib
    );

    if let Some(id) = elf
        .iter_note_headers(&mmap)
        .into_iter()
        .flatten()
        .flatten()
        .find(|n| n.name == "GNU" && n.n_type == 3)
        .map(|n| {
            n.desc
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        })
    {
        let _ = writeln!(out, "  build_id: {id}");
    }
    let _ = writeln!(out, "  dt_needed: {:?}", elf.libraries);

    let _ = writeln!(
        out,
        "  program_headers (PT_LOAD/PT_NOTE only, of {} total):",
        elf.program_headers.len()
    );
    for (i, ph) in elf
        .program_headers
        .iter()
        .enumerate()
        .filter(|(_, ph)| ph.p_type == PT_LOAD || ph.p_type == PT_NOTE)
    {
        let _ = writeln!(
            out,
            "    [{i}] p_type=0x{:x} vaddr=0x{:x} filesz={} memsz={} flags=0x{:x} align=0x{:x}",
            ph.p_type, ph.p_vaddr, ph.p_filesz, ph.p_memsz, ph.p_flags, ph.p_align
        );
    }

    let mut has_expected = false;
    let _ = writeln!(out, "  sections ({} total):", elf.section_headers.len());
    for (i, sh) in elf.section_headers.iter().enumerate() {
        let name = elf.shdr_strtab.get_at(sh.sh_name).unwrap_or("<no-name>");
        if name.strip_prefix('.').unwrap_or(name) == expected_secname {
            has_expected = true;
        }
        let _ = writeln!(
            out,
            "    [{i:>3}] {name:<32} type=0x{:x} addr=0x{:x} size={} flags=0x{:x}",
            sh.sh_type, sh.sh_addr, sh.sh_size, sh.sh_flags
        );
    }
    let _ = writeln!(out, "  has_{expected_secname}_section: {has_expected}");
    out
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn map_file_readonly(path: &Path, file_kind: &str) -> Result<Mmap> {
    let file = File::open(path).map_err(|e| {
        Error::OsError(format!(
            "Cannot open {file_kind} '{}': {}",
            path.display(),
            e
        ))
    })?;

    // SAFETY: Memory-mapping a file is safe when:
    // - The file handle is valid (checked by File::open above)
    // - We treat the mapped memory as read-only (Mmap default)
    // - The file is not modified while mapped by this process
    unsafe { Mmap::map(&file) }.map_err(|e| {
        Error::OsError(format!(
            "Cannot memory map {file_kind} '{}': {}",
            path.display(),
            e
        ))
    })
}

/// Find `PyRuntime` address in a live process.
///
/// Platform-specific implementation details are hidden via cfg attributes.
///
/// # Errors
/// Returns an error if the Python runtime section cannot be located in the process.
pub fn get_py_runtime_address(pid: i32) -> Result<usize> {
    tracing::trace!(
        target: "chronon::runtime::search",
        pid,
        "searching for PyRuntime section"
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
            tracing::trace!(
                target: "chronon::runtime::search",
                pid,
                candidate,
                "trying macOS runtime search candidate"
            );
            let address = search_process_maps_macos(pid, &task, "PyRuntime", candidate)?;
            if address != 0 {
                tracing::trace!(
                    target: "chronon::runtime::search",
                    pid,
                    runtime_addr = %format!("0x{address:x}"),
                    candidate,
                    "found PyRuntime section"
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
fn resolve_core_python_load_bias(
    elf: &goblin::elf::Elf,
    python_lib: &chronon_process::process::corefile::SharedLibrary,
) -> Result<u64> {
    use chronon_process::elf::collect_load_segments;
    use chronon_process::elf::compute_vma_bias_for_mapping_strict;

    if python_lib.is_rendezvous {
        return Ok(python_lib.avma_start);
    }

    let segments = collect_load_segments(elf);
    let mapping_size = python_lib.avma_end.saturating_sub(python_lib.avma_start);
    compute_vma_bias_for_mapping_strict(
        &segments,
        python_lib.file_off_start,
        python_lib.avma_start,
        mapping_size,
    )
    .ok_or_else(|| {
        Error::InvalidData(format!(
            "Could not correlate Python core mapping 0x{:x}-0x{:x} (file offset 0x{:x}) in '{}' to an ELF PT_LOAD contribution",
            python_lib.avma_start,
            python_lib.avma_end,
            python_lib.file_off_start,
            python_lib.path.display(),
        ))
    })
}

#[cfg(target_os = "linux")]
pub fn get_py_runtime_address_from_core(
    core: &chronon_process::process::corefile::CoreFileProcess,
) -> Result<usize> {
    use goblin::elf::Elf;

    // Try libpython first (shared library builds), then python executable (static builds)
    let python_lib = core
        .find_python_library()
        .ok_or_else(|| Error::NotPython("Python binary not found in core file link_map".into()))?;

    let python_path = &python_lib.path;

    let mmap = map_file_readonly(python_path, "Python binary")?;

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
            elf.shdr_strtab
                .get_at(s.sh_name)
                .is_some_and(chronon_process::startup::is_pyruntime_section_name)
        })
        .ok_or_else(|| Error::NotPython("PyRuntime section not found in Python binary".into()))?;

    let load_bias = resolve_core_python_load_bias(&elf, python_lib)?;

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

        entries.push(ProcMapsEntry {
            start_addr: start,
            end_addr: end,
            perms: parts[1].to_string(),
            offset,
            path: parts[5].to_string(),
        });
    }

    entries
}

#[cfg(target_os = "linux")]
fn map_proc_maps_read_error(pid: i32, maps_file_path: &str, err: std::io::Error) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => Error::ProcessNotFound(format!("pid {pid}")),
        std::io::ErrorKind::PermissionDenied => Error::PermissionDenied(format!(
            "Cannot read process memory map file '{maps_file_path}' for PID {pid}: {err}"
        )),
        _ => Error::OsError(format!(
            "Cannot read process memory map file '{maps_file_path}' for PID {pid}: {err}"
        )),
    }
}

#[cfg(target_os = "linux")]
fn search_process_maps(pid: i32, secname: &str, substr: &str) -> Result<usize> {
    let maps_file_path = format!("/proc/{pid}/maps");
    let maps_content = std::fs::read_to_string(&maps_file_path)
        .map_err(|e| map_proc_maps_read_error(pid, &maps_file_path, e))?;

    // libpython can show up many times in /proc/PID/maps and a filename match
    // alone isn't enough to pick the live load:
    //   - `ctypes` (and anything else that calls `dlopen()` on libpython)
    //     causes the dynamic linker to materialise a SECOND PT_LOAD chain for
    //     the same .so. Its `_PyRuntime` is never initialised; if we accept
    //     that copy we read garbage. (CPython gh-144563.)
    //   - Application code may `mmap()` the libpython file directly to
    //     inspect it; those windows live at non-zero file offsets and don't
    //     correspond to a live runtime at all.
    // Iterate every plausible candidate and read 8 bytes at the would-be
    // `_PyRuntime` address; only the live load contains the b"xdebugpy"
    // cookie that CPython writes during runtime initialisation. Skip the
    // others and keep scanning. Mirrors the upstream CPython fix.
    let process = chronon_process::LinuxProcess::new(pid)?;

    // Same .so often shows up many times in /proc/PID/maps; cache the
    // section's load-relative offset so we ELF-parse each unique file once.
    let mut section_offset_by_path: std::collections::HashMap<String, Option<usize>> =
        std::collections::HashMap::new();

    let mut total_entries = 0usize;
    let mut candidates_examined = 0usize;
    let mut cookie_mismatches = 0usize;

    for entry in parse_proc_maps(&maps_content) {
        total_entries += 1;
        if entry.path.starts_with('[') && entry.path.ends_with(']') {
            continue;
        }
        let filename = entry.path.rsplit('/').next().unwrap_or(&entry.path);
        if !filename.contains(substr) {
            continue;
        }
        candidates_examined += 1;

        let candidate = match section_offset_by_path.get(&entry.path) {
            Some(Some(offset)) => entry.start_addr + offset,
            Some(None) => continue,
            None => match elf_section_load_offset(secname, Path::new(&entry.path)) {
                Ok(computed) => {
                    section_offset_by_path.insert(entry.path.clone(), computed);
                    match computed {
                        Some(offset) => entry.start_addr + offset,
                        None => continue,
                    }
                }
                // Deleted .so: section headers aren't mapped, so scan for the
                // `b"xdebugpy"` cookie in `_PyRuntime` instead. Only meaningful
                // for the PyRuntime search; other lookups just bubble the error.
                Err(_) if secname == "PyRuntime" && !Path::new(&entry.path).exists() => {
                    match scan_mapping_for_pyruntime_cookie(&process, &entry) {
                        Some(base) => base,
                        None => continue,
                    }
                }
                Err(e) => return Err(e),
            },
        };

        if !validate_pyruntime_cookie(&process, candidate)? {
            cookie_mismatches += 1;
            // debug, not trace: in release builds (`tracing/release_max_level_debug`)
            // this is the only signal that says *which* libpython mapping chronon
            // skipped. Without it, an "no PyRuntime found" failure with N
            // candidates is unfalsifiable from logs.
            tracing::debug!(
                target: "chronon::runtime::search",
                pid, section = secname,
                runtime_addr = %format!("0x{candidate:x}"),
                offset = %format!("0x{:x}", entry.offset),
                path = %entry.path,
                "candidate did not contain the PyRuntime cookie; continuing scan"
            );
            continue;
        }

        // debug, not trace: same reasoning. Names the mapping chronon committed to.
        tracing::debug!(
            target: "chronon::runtime::search",
            pid,
            section = secname,
            runtime_addr = %format!("0x{candidate:x}"),
            path = entry.path,
            "found runtime section in mapped image"
        );
        return Ok(candidate);
    }

    Err(Error::NotPython(format!(
        "Failed to find {secname} section in process {pid} (scanned {total_entries} maps entries, {candidates_examined} matched filename hint '{substr}', {cookie_mismatches} rejected by cookie check)"
    )))
}

/// Compute the load-relative offset of `secname` inside an ELF file, or
/// `None` if the section is absent.
#[cfg(target_os = "linux")]
fn elf_section_load_offset(secname: &str, elf_file: &Path) -> Result<Option<usize>> {
    let mmap = map_file_readonly(elf_file, "ELF file")?;
    find_section_in_elf(&mmap, secname, elf_file)
}

/// Probe a candidate `_PyRuntime` address for the `b"xdebugpy"` cookie that
/// CPython writes during runtime initialisation. The patched 3.12 fork puts
/// the cookie at `PY312_DEBUG_OFFSETS_OFFSET` instead of offset 0, so we
/// accept a match at either location. A non-permission read failure
/// (candidate not mapped) counts as a mismatch: exactly the
/// duplicate-mapping case we want to skip past. Permission errors, on the
/// other hand, are process-wide (ptrace_scope, YAMA, seccomp) and must
/// surface so the caller can stop scanning.
#[cfg(target_os = "linux")]
fn validate_pyruntime_cookie<P: chronon_process::ProcessMemory>(
    process: &P,
    addr: usize,
) -> Result<bool> {
    use crate::offsets::{PY312_DEBUG_OFFSETS_OFFSET, PY_DEBUG_COOKIE};
    use chronon_process::RemoteAddress;

    let cookie_at = |off: usize| match process.read_value::<[u8; 8]>(RemoteAddress::new(addr + off))
    {
        Ok(bytes) => Ok(bytes == *PY_DEBUG_COOKIE),
        Err(err) if err.is_permission_denied() => Err(err),
        Err(_) => Ok(false),
    };
    Ok(cookie_at(0)? || cookie_at(PY312_DEBUG_OFFSETS_OFFSET)?)
}

/// Recover `_PyRuntime` by scanning a writable mapping for the `b"xdebugpy"`
/// cookie. Used when libpython's on-disk file is gone, so we can't read its
/// section headers.
#[cfg(target_os = "linux")]
fn scan_mapping_for_pyruntime_cookie<P: chronon_process::ProcessMemory>(
    process: &P,
    entry: &ProcMapsEntry,
) -> Option<usize> {
    use crate::offsets::PY_DEBUG_COOKIE;
    use chronon_process::RemoteAddress;

    // The cookie only lives in writable `.PyRuntime` data, so skip RO mappings.
    if !entry.perms.contains('w') {
        return None;
    }
    let len = entry.end_addr.checked_sub(entry.start_addr)?;

    // Overlap by `cookie.len() - 1` so a cookie straddling a chunk is still found.
    const CHUNK: usize = 1 << 20;
    let overlap = PY_DEBUG_COOKIE.len() - 1;
    let mut pos = 0usize;
    while pos < len {
        let want = CHUNK.min(len - pos);
        let bytes = process
            .read_memory(RemoteAddress::new(entry.start_addr + pos), want)
            .ok()?;
        for off in memchr::memmem::find_iter(&bytes, &PY_DEBUG_COOKIE[..]) {
            let cookie_addr = entry.start_addr + pos + off;
            if let Some(base) = pyruntime_base_from_cookie_hit(process, cookie_addr) {
                return Some(base);
            }
        }
        if want <= overlap {
            break;
        }
        pos += want - overlap;
    }
    None
}

/// Resolve a cookie hit to the `_PyRuntime` base. The cookie sits at offset 0
/// in `PyDebugOffsetsHeader` (3.13+) or `PY312_DEBUG_OFFSETS_OFFSET` into
/// `_PyRuntime` (patched 3.12 fork). Probe the `version` field of each layout
/// to disambiguate; unrecognised versions are false positives.
#[cfg(target_os = "linux")]
fn pyruntime_base_from_cookie_hit<P: chronon_process::ProcessMemory>(
    process: &P,
    cookie_addr: usize,
) -> Option<usize> {
    use crate::offsets::v312::PyDebugOffsets312;
    use crate::offsets::{
        debug_offsets_size_for_version, PyDebugOffsetsHeader, PY312_DEBUG_OFFSETS_OFFSET,
    };
    use chronon_process::RemoteAddress;

    // offset_of!(_, cookie) is 0 in both structs; keep the subtraction explicit
    // so a future field shuffle still computes the right distance.
    const VERSION_OFF_3_13PLUS: usize = std::mem::offset_of!(PyDebugOffsetsHeader, version)
        - std::mem::offset_of!(PyDebugOffsetsHeader, cookie);
    const VERSION_OFF_3_12PATCHED: usize = std::mem::offset_of!(PyDebugOffsets312, version)
        - std::mem::offset_of!(PyDebugOffsets312, cookie);

    let probe = |version_off: usize| -> Option<(u32, u32)> {
        let raw: u64 = process
            .read_value(RemoteAddress::new(cookie_addr + version_off))
            .ok()?;
        let major = ((raw >> 24) & 0xFF) as u32;
        let minor = ((raw >> 16) & 0xFF) as u32;
        debug_offsets_size_for_version(major, minor).map(|_| (major, minor))
    };

    // 3.13+ stores its header at offset 0, so the cookie IS the runtime base.
    if let Some((_, minor)) = probe(VERSION_OFF_3_13PLUS) {
        if minor != 12 {
            return Some(cookie_addr);
        }
    }
    if let Some((_, 12)) = probe(VERSION_OFF_3_12PATCHED) {
        return cookie_addr.checked_sub(PY312_DEBUG_OFFSETS_OFFSET);
    }
    None
}

/// Find a section's runtime address in ELF data.
///
/// # Errors
/// Returns an error if the ELF cannot be parsed or has no `PT_LOAD` segment.
#[cfg(target_os = "linux")]
pub fn find_section_in_elf(data: &[u8], secname: &str, elf_file: &Path) -> Result<Option<usize>> {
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
        return Ok(None);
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
    let result = section.sh_addr as usize - elf_load_addr as usize;

    Ok(Some(result))
}

/// Wrap a macOS permission failure in [`Error::PermissionDenied`] with the
/// shared entitlement guidance, so log/cause chains for `task_for_pid` and
/// `mach_vm_read_overwrite` failures all read the same way.
#[cfg(target_os = "macos")]
fn macos_permission_denied(detail: impl std::fmt::Display) -> Error {
    Error::PermissionDenied(format!(
        "{detail}. This typically requires running as root or having the \
         'com.apple.system-task-ports' entitlement."
    ))
}

#[cfg(target_os = "macos")]
fn pid_to_task(pid: i32) -> Result<chronon_process::process::macos::OwnedMachPort> {
    chronon_process::process::macos::get_task_for_pid(pid).map_err(|e| match e {
        Error::ProcessNotFound(_) => e,
        _ => macos_permission_denied(format!("Cannot get task port for PID {pid}")),
    })
}

#[cfg(target_os = "macos")]
fn search_process_maps_macos(
    pid: i32,
    task: &chronon_process::process::macos::OwnedMachPort,
    secname: &str,
    substr: &str,
) -> Result<usize> {
    use mach2::kern_return::KERN_SUCCESS;
    use mach2::vm::mach_vm_read_overwrite;
    use mach2::vm_types::mach_vm_size_t;
    use std::ops::ControlFlow;

    // Count any non-success read (KERN_PROTECTION_FAILURE / KERN_INVALID_TASK /
    // KERN_FAILURE depending on macOS version) as a denial. If we walk off
    // the end without finding the section but saw at least one denial,
    // surface a permission failure instead of "not Python". Any-denial
    // matters here because the arm64 stub pages noted below can read as
    // garbage and would have defeated a strict all-denied gate.
    let mut header_reads_denied = 0usize;

    let result = chronon_process::process::macos::for_each_mapped_region(pid, task, |region| {
        if !region.is_readable() || !region.is_executable() {
            return ControlFlow::Continue(());
        }

        if !region.filename().starts_with(substr) {
            return ControlFlow::Continue(());
        }

        // Validate this region is the actual Mach-O __TEXT base by checking
        // for the MH_MAGIC_64 header. On macOS arm64, dyld may create small
        // branch island/stub pages associated with a library that are NOT the
        // __TEXT segment. Using a stub address as the ASLR base corrupts the
        // slide computation and produces wrong section addresses.
        let mut magic_bytes = [0u8; 4];
        let mut read_size: mach_vm_size_t = 0;
        let kr = unsafe {
            mach_vm_read_overwrite(
                task.raw(),
                region.address,
                4,
                magic_bytes.as_mut_ptr() as u64,
                &raw mut read_size,
            )
        };
        if kr != KERN_SUCCESS {
            header_reads_denied += 1;
            return ControlFlow::Continue(());
        }
        let magic = u32::from_le_bytes(magic_bytes);
        let is_macho_header = read_size == 4
            && (magic == goblin::mach::header::MH_MAGIC_64
                || magic == goblin::mach::header::MH_MAGIC);
        if !is_macho_header {
            return ControlFlow::Continue(());
        }

        match search_macho_file(secname, Path::new(region.path), region.address as usize) {
            Ok(result) if result != 0 => ControlFlow::Break(Ok(result)),
            Ok(_) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(Err(e)),
        }
    })?;

    match result {
        ControlFlow::Break(r) => r,
        ControlFlow::Continue(()) if header_reads_denied > 0 => {
            Err(macos_permission_denied(format!(
                "Cannot read memory from PID {pid} via mach_vm_read_overwrite \
                 ({header_reads_denied} candidate {substr} region read(s) denied by the kernel)"
            )))
        }
        ControlFlow::Continue(()) => Ok(0),
    }
}

#[cfg(target_os = "macos")]
fn search_macho_file(secname: &str, path: &Path, base: usize) -> Result<usize> {
    use goblin::mach::{Mach, MachO};
    let mmap = map_file_readonly(path, "binary file")?;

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
                path: "/usr/bin/python3".to_string(),
            },
            ProcMapsEntry {
                start_addr: 0x5600_0000_1000,
                end_addr: 0x5600_0010_0000,
                perms: "r-xp".to_string(),
                offset: 0x1000,
                path: "/usr/bin/python3".to_string(),
            },
            ProcMapsEntry {
                start_addr: 0x7f00_0000_0000,
                end_addr: 0x7f00_0000_1000,
                perms: "r--p".to_string(),
                offset: 0,
                path: "/usr/lib/libpython3.so".to_string(),
            },
            ProcMapsEntry {
                start_addr: 0x7fff_ffff_0000,
                end_addr: 0x7fff_ffff_f000,
                perms: "r-xp".to_string(),
                offset: 0,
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

    #[test]
    fn test_validate_pyruntime_cookie_at_offset_zero() {
        // Standard CPython 3.13+ layout: cookie sits at the start of
        // `_PyRuntime`.
        use crate::offsets::PY_DEBUG_COOKIE;
        use chronon_process::MockProcess;

        let mock = MockProcess::new(1);
        let runtime_addr: usize = 0x7000_0000_0000;
        mock.set_memory(runtime_addr, PY_DEBUG_COOKIE);

        assert!(validate_pyruntime_cookie(&mock, runtime_addr).unwrap());
    }

    #[test]
    fn test_validate_pyruntime_cookie_at_312_offset() {
        // Patched 3.12 fork: cookie sits at `PY312_DEBUG_OFFSETS_OFFSET` bytes
        // into `_PyRuntime`, not at the start.
        use crate::offsets::{PY312_DEBUG_OFFSETS_OFFSET, PY_DEBUG_COOKIE};
        use chronon_process::MockProcess;

        let mock = MockProcess::new(1);
        let runtime_addr: usize = 0x7000_0000_0000;
        mock.set_memory(runtime_addr + PY312_DEBUG_OFFSETS_OFFSET, PY_DEBUG_COOKIE);

        assert!(validate_pyruntime_cookie(&mock, runtime_addr).unwrap());
    }

    #[test]
    fn test_validate_pyruntime_cookie_rejects_unmapped() {
        // Bogus address: read fails. The helper must report a mismatch
        // rather than panicking or accidentally succeeding; this is the
        // failure mode that lets the search loop skip past unhealthy
        // candidates from `ctypes` dlopen or rogue file mmaps.
        use chronon_process::MockProcess;
        let mock = MockProcess::new(1);
        assert!(!validate_pyruntime_cookie(&mock, 0xdead_beef).unwrap());
    }

    #[test]
    fn test_validate_pyruntime_cookie_rejects_wrong_bytes() {
        // Address is mapped but contains something else (e.g., we landed in
        // a duplicate libpython mapping where `_PyRuntime` was never
        // initialised, so the cookie was never written).
        use crate::offsets::PY312_DEBUG_OFFSETS_OFFSET;
        use chronon_process::MockProcess;

        let mock = MockProcess::new(1);
        let runtime_addr: usize = 0x7000_0000_0000;
        mock.set_memory(runtime_addr, b"NOTAPYRT");
        mock.set_memory(runtime_addr + PY312_DEBUG_OFFSETS_OFFSET, b"alsobad!");

        assert!(!validate_pyruntime_cookie(&mock, runtime_addr).unwrap());
    }

    #[test]
    fn test_validate_pyruntime_cookie_propagates_permission_denied() {
        // EPERM/EACCES is process-wide (ptrace_scope, YAMA, seccomp) — the
        // helper must surface it, not pretend it's a cookie mismatch. That
        // misclassification is what turned permission errors into a
        // confusing "not Python" message.
        use chronon_process::{ProcessMemory, RemoteAddress};

        struct DeniedProcess;
        impl ProcessMemory for DeniedProcess {
            fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
                Err(Error::memory_read(
                    addr.as_usize(),
                    buf.len(),
                    std::io::Error::from_raw_os_error(libc::EPERM),
                ))
            }
            fn write(&self, _: RemoteAddress, _: &[u8]) -> Result<()> {
                unreachable!("validate_pyruntime_cookie does not write")
            }
            fn pid(&self) -> i32 {
                1
            }
        }

        let err = validate_pyruntime_cookie(&DeniedProcess, 0x7000_0000_0000).unwrap_err();
        assert!(err.is_permission_denied(), "got {err:?}");
    }

    #[test]
    fn test_validate_pyruntime_cookie_accepts_either_offset() {
        // Defensive: a candidate may have garbage at offset 0 but a valid
        // cookie at the 3.12 offset, or vice versa. Either is enough.
        use crate::offsets::{PY312_DEBUG_OFFSETS_OFFSET, PY_DEBUG_COOKIE};
        use chronon_process::MockProcess;

        let mock = MockProcess::new(1);
        let addr_a: usize = 0x1000_0000;
        mock.set_memory(addr_a, PY_DEBUG_COOKIE);
        mock.set_memory(addr_a + PY312_DEBUG_OFFSETS_OFFSET, b"junkjunk");
        assert!(validate_pyruntime_cookie(&mock, addr_a).unwrap());

        let addr_b: usize = 0x2000_0000;
        mock.set_memory(addr_b, b"junkjunk");
        mock.set_memory(addr_b + PY312_DEBUG_OFFSETS_OFFSET, PY_DEBUG_COOKIE);
        assert!(validate_pyruntime_cookie(&mock, addr_b).unwrap());
    }

    /// Pack a `PY_VERSION_HEX` with just major/minor. Mirrors the decoders in
    /// `PyDebugOffsetsHeader::{major,minor}_version` which read bits 24..32
    /// and 16..24 respectively.
    #[cfg(target_os = "linux")]
    fn py_version_hex(major: u32, minor: u32) -> u64 {
        (u64::from(major) << 24) | (u64::from(minor) << 16)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_pyruntime_base_from_cookie_hit_upstream_3_13plus_returns_cookie_addr() {
        // 3.13+ layout: header sits at offset 0, so cookie addr IS runtime base.
        use crate::offsets::{PyDebugOffsetsHeader, PY_DEBUG_COOKIE};
        use chronon_process::MockProcess;

        let header = PyDebugOffsetsHeader {
            cookie: *PY_DEBUG_COOKIE,
            version: py_version_hex(3, 14),
        };
        let mock = MockProcess::new(1);
        let cookie_addr: usize = 0x7000_0000_0000;
        mock.set_memory(cookie_addr, bytemuck::bytes_of(&header));

        assert_eq!(
            pyruntime_base_from_cookie_hit(&mock, cookie_addr),
            Some(cookie_addr),
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_pyruntime_base_from_cookie_hit_patched_3_12_backs_off_to_runtime_base() {
        // 3.12 patched: header sits PY312_DEBUG_OFFSETS_OFFSET into _PyRuntime,
        // so runtime base = cookie_addr minus that offset.
        use crate::offsets::v312::PyDebugOffsets312;
        use crate::offsets::{PY312_DEBUG_OFFSETS_OFFSET, PY_DEBUG_COOKIE};
        use bytemuck::Zeroable;
        use chronon_process::MockProcess;

        let mut offsets = PyDebugOffsets312::zeroed();
        offsets.cookie[..PY_DEBUG_COOKIE.len()].copy_from_slice(PY_DEBUG_COOKIE);
        offsets.version = py_version_hex(3, 12);

        let mock = MockProcess::new(1);
        let runtime_addr: usize = 0x7000_0000_0000;
        let cookie_addr = runtime_addr + PY312_DEBUG_OFFSETS_OFFSET;
        mock.set_memory(cookie_addr, bytemuck::bytes_of(&offsets));

        assert_eq!(
            pyruntime_base_from_cookie_hit(&mock, cookie_addr),
            Some(runtime_addr),
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_pyruntime_base_from_cookie_hit_rejects_unknown_version() {
        // Stray "xdebugpy" with an unsupported version is a false positive; the
        // scan loop relies on None to keep walking for the real one.
        use crate::offsets::{PyDebugOffsetsHeader, PY_DEBUG_COOKIE};
        use chronon_process::MockProcess;

        let header = PyDebugOffsetsHeader {
            cookie: *PY_DEBUG_COOKIE,
            version: py_version_hex(3, 11),
        };
        let mock = MockProcess::new(1);
        let cookie_addr: usize = 0x7000_0000_0000;
        mock.set_memory(cookie_addr, bytemuck::bytes_of(&header));

        assert_eq!(pyruntime_base_from_cookie_hit(&mock, cookie_addr), None);
    }
}

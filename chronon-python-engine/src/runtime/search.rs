//! Runtime Search - Find Python runtime address in remote processes and cores.
//!
//! Locates the `PyRuntime` section via /proc/PID/maps (Linux), `mach_vm_region` (macOS),
//! or `link_map` chain (core files).

use std::fs::File;
use std::path::Path;

#[cfg(target_os = "linux")]
use chronon_process::proc_maps::{proc_maps_entries, ProcMapEntry};
use chronon_process::{BinaryFormat, Error, Result};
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
        .ok()
        .flatten()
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
    let entries = match proc_maps_entries(&maps) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(target: "chronon::runtime::search", pid, %error, "could not parse process mappings for diagnostics");
            return;
        }
    };
    let candidates: Vec<_> = entries
        .into_iter()
        .filter_map(|entry| {
            if entry.is_special() {
                return None;
            }
            let path = entry.into_path()?;
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.contains(substr))
                .then_some(path)
        })
        .filter(|path| seen.insert(path.clone()))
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
fn dump_elf_diagnostics(path: &Path, expected_secname: &str) -> String {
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
        Error::Io(e).with_context(format!("cannot open {file_kind} '{}'", path.display()))
    })?;

    // SAFETY: Memory-mapping a file is safe when:
    // - The file handle is valid (checked by File::open above)
    // - We treat the mapped memory as read-only (Mmap default)
    // - The file is not modified while mapped by this process
    unsafe { Mmap::map(&file) }.map_err(|e| {
        Error::Io(e).with_context(format!(
            "cannot memory map {file_kind} '{}'",
            path.display()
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
            if let Some(address) = search_process_maps_macos(pid, &task, "PyRuntime", candidate)? {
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
        Err(Error::RuntimeSearchUnsupported)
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
    use chronon_process::elf::compute_vma_bias_for_mapping_strict_pagesz;

    if python_lib.is_rendezvous {
        return Ok(python_lib.avma_start);
    }

    let segments = collect_load_segments(elf);
    let mapping_size = python_lib.avma_end.saturating_sub(python_lib.avma_start);
    compute_vma_bias_for_mapping_strict_pagesz(
        &segments,
        python_lib.file_off_start,
        python_lib.avma_start,
        mapping_size,
        python_lib.page_size,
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

    let elf = Elf::parse(&mmap).map_err(|source| Error::BinaryParse {
        format: BinaryFormat::Elf,
        path: Some(python_path.clone()),
        source,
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

#[cfg(target_os = "linux")]
fn map_proc_maps_read_error(pid: i32, maps_file_path: &str, err: std::io::Error) -> Error {
    match err.kind() {
        std::io::ErrorKind::NotFound => Error::ProcessNotFound { pid },
        std::io::ErrorKind::PermissionDenied => Error::permission_denied(format!(
            "Cannot read process memory map file '{maps_file_path}' for PID {pid}: {err}"
        )),
        _ => Error::Io(err).with_context(format!(
            "cannot read process memory map file '{maps_file_path}' for PID {pid}"
        )),
    }
}

#[cfg(target_os = "linux")]
fn search_process_maps(pid: i32, secname: &str, substr: &str) -> Result<usize> {
    use crate::offsets::{probe_debug_offsets, DebugOffsetsError};
    use chronon_process::ProcessMemory;
    use chronon_process::RemoteAddress;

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
    let mut section_offset_by_path: std::collections::HashMap<std::path::PathBuf, Option<usize>> =
        std::collections::HashMap::new();

    let mut total_entries = 0usize;
    let mut candidates_examined = 0usize;
    let mut unusable_candidates = 0usize;
    let mut uninitialized_candidates = 0usize;
    let mut first_candidate_error = None;
    // A cookie-valid candidate whose CPython version we don't support. Returned
    // only if no live runtime is found, so the attach reports the real version
    // instead of a generic "not Python".
    let mut unsupported_fallback: Option<usize> = None;

    for entry in proc_maps_entries(&maps_content)
        .map_err(|source| Error::ProcMapsParse { source })?
        .into_iter()
    {
        total_entries += 1;
        if entry.is_special() {
            continue;
        }
        let Some(path) = entry.path() else {
            continue;
        };
        let filename = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or_default();
        if !filename.contains(substr) {
            continue;
        }
        candidates_examined += 1;

        let candidate = match section_offset_by_path.get(path) {
            Some(Some(offset)) => entry.address_range.start + offset,
            Some(None) => continue,
            None => match elf_section_load_offset(secname, path) {
                Ok(computed) => {
                    section_offset_by_path.insert(path.to_path_buf(), computed);
                    match computed {
                        Some(offset) => entry.address_range.start + offset,
                        None => continue,
                    }
                }
                // Deleted .so: section headers aren't mapped, so scan for the
                // `b"xdebugpy"` cookie in `_PyRuntime` instead. Only meaningful
                // for the PyRuntime search; other lookups just bubble the error.
                Err(_) if secname == "PyRuntime" && (entry.is_deleted() || !path.exists()) => {
                    match scan_mapping_for_pyruntime_cookie(&process, &entry) {
                        Some(base) => base,
                        None => continue,
                    }
                }
                Err(e) => {
                    section_offset_by_path.insert(path.to_path_buf(), None);
                    unusable_candidates += 1;
                    tracing::debug!(
                        target: "chronon::runtime::search",
                        pid, section = secname,
                        path = %path.display(),
                        "candidate image is unreadable ({e}); continuing scan"
                    );
                    if first_candidate_error.is_none() {
                        first_candidate_error = Some(e);
                    }
                    continue;
                }
            },
        };

        let addr = RemoteAddress::new(candidate);
        let offsets = match probe_debug_offsets(&process, addr) {
            Ok((offsets, _variant)) => offsets,
            // Cookie present but a version we can't lay out: remember it so the
            // final error can name the real version instead of "not Python".
            Err(DebugOffsetsError::UnsupportedVersion { .. }) => {
                unsupported_fallback.get_or_insert(candidate);
                continue;
            }
            // Process-wide denial must stop the scan; everything else (no cookie,
            // torn/unparseable table, a torn read) is just a candidate to skip.
            Err(DebugOffsetsError::Read(err)) if err.is_permission_denied() => return Err(err),
            Err(e) => {
                unusable_candidates += 1;
                tracing::debug!(
                    target: "chronon::runtime::search",
                    pid, section = secname,
                    runtime_addr = %format!("0x{candidate:x}"),
                    path = %path.display(),
                    "candidate has no usable PyRuntime ({e:?}); continuing scan"
                );
                continue;
            }
        };

        // Only the copy `Py_Initialize` ran for has a non-null `interpreters_head`.
        let Some(interpreters_head_address) =
            addr.checked_add(offsets.runtime_state.interpreters_head.as_usize())
        else {
            continue;
        };
        match process.read_ptr(interpreters_head_address) {
            Ok(head) if !head.is_null() => {
                tracing::debug!(
                    target: "chronon::runtime::search",
                    pid, section = secname,
                    runtime_addr = %format!("0x{candidate:x}"),
                    path = %path.display(),
                    "found live runtime section in mapped image"
                );
                return Ok(candidate);
            }
            Ok(_) => {
                uninitialized_candidates += 1;
                tracing::debug!(
                    target: "chronon::runtime::search",
                    pid, section = secname,
                    runtime_addr = %format!("0x{candidate:x}"),
                    path = %path.display(),
                    "candidate cookie matched but has no live interpreter \
                     (uninitialised duplicate); continuing scan"
                );
                continue;
            }
            Err(err) if err.is_permission_denied() => return Err(err),
            Err(e) => {
                unusable_candidates += 1;
                tracing::debug!(
                    target: "chronon::runtime::search",
                    pid, section = secname,
                    runtime_addr = %format!("0x{candidate:x}"),
                    path = %path.display(),
                    "candidate `interpreters_head` unreadable ({e:?}); continuing scan"
                );
                continue;
            }
        }
    }

    // No live runtime. Prefer surfacing a real "unsupported version" over a
    // generic "not Python": return the cookie-valid candidate so the attach
    // path reports the precise version.
    if let Some(addr) = unsupported_fallback {
        return Ok(addr);
    }
    if let Some(error) = first_candidate_error {
        return Err(error);
    }

    Err(Error::NotPython(format!(
        "Failed to find {secname} section in process {pid} (scanned {total_entries} maps entries, {candidates_examined} matched filename hint '{substr}', {unusable_candidates} had no usable PyRuntime, {uninitialized_candidates} had a valid cookie but no live interpreter)"
    )))
}

/// Compute the load-relative offset of `secname` inside an ELF file, or
/// `None` if the section is absent.
#[cfg(target_os = "linux")]
fn elf_section_load_offset(secname: &str, elf_file: &Path) -> Result<Option<usize>> {
    let mmap = map_file_readonly(elf_file, "ELF file")?;
    find_section_in_elf(&mmap, secname, elf_file)
}

/// Recover `_PyRuntime` by scanning a writable mapping for the `b"xdebugpy"`
/// cookie. Used when libpython's on-disk file is gone, so we can't read its
/// section headers.
#[cfg(target_os = "linux")]
fn scan_mapping_for_pyruntime_cookie<P: chronon_process::ProcessMemory>(
    process: &P,
    entry: &ProcMapEntry,
) -> Option<usize> {
    use crate::offsets::PY_DEBUG_COOKIE;
    use chronon_process::RemoteAddress;

    // The cookie only lives in writable `.PyRuntime` data, so skip RO mappings.
    if !entry.permissions.is_writable() {
        return None;
    }
    let len = entry
        .address_range
        .end
        .checked_sub(entry.address_range.start)?;

    // Overlap by `cookie.len() - 1` so a cookie straddling a chunk is still found.
    const CHUNK: usize = 1 << 20;
    let overlap = PY_DEBUG_COOKIE.len() - 1;
    let mut pos = 0usize;
    while pos < len {
        let want = CHUNK.min(len - pos);
        let bytes = process
            .read_memory(RemoteAddress::new(entry.address_range.start + pos), want)
            .ok()?;
        for off in memchr::memmem::find_iter(&bytes, &PY_DEBUG_COOKIE[..]) {
            let cookie_addr = entry.address_range.start + pos + off;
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
fn find_section_in_elf(data: &[u8], secname: &str, elf_file: &Path) -> Result<Option<usize>> {
    use goblin::elf::{program_header::PT_LOAD, Elf};

    let elf = Elf::parse(data).map_err(|source| Error::BinaryParse {
        format: BinaryFormat::Elf,
        path: Some(elf_file.to_path_buf()),
        source,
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
    Error::permission_denied(format!(
        "{detail}. This typically requires running as root or having the \
         'com.apple.system-task-ports' entitlement."
    ))
}

#[cfg(target_os = "macos")]
fn pid_to_task(pid: i32) -> Result<chronon_process::process::macos::OwnedMachPort> {
    chronon_process::process::macos::get_task_for_pid(pid).map_err(|e| match e {
        Error::ProcessNotFound { .. } => e,
        _ => macos_permission_denied(format!("Cannot get task port for PID {pid}")),
    })
}

#[cfg(target_os = "macos")]
fn search_process_maps_macos(
    pid: i32,
    task: &chronon_process::process::macos::OwnedMachPort,
    secname: &str,
    substr: &str,
) -> Result<Option<usize>> {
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
            Ok(Some(result)) => ControlFlow::Break(Ok(Some(result))),
            Ok(None) => ControlFlow::Continue(()),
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
        ControlFlow::Continue(()) => Ok(None),
    }
}

#[cfg(target_os = "macos")]
fn search_macho_file(secname: &str, path: &Path, base: usize) -> Result<Option<usize>> {
    use goblin::mach::{Mach, MachO};
    let mmap = map_file_readonly(path, "binary file")?;

    let mach = Mach::parse(&mmap).map_err(|source| Error::BinaryParse {
        format: BinaryFormat::MachO,
        path: Some(path.to_path_buf()),
        source,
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
                let arch = arch.map_err(|source| Error::BinaryParse {
                    format: BinaryFormat::FatMachO,
                    path: Some(path.to_path_buf()),
                    source,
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
                    let macho = MachO::parse(data, 0).map_err(|source| Error::BinaryParse {
                        format: BinaryFormat::MachOSlice,
                        path: Some(path.to_path_buf()),
                        source,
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
fn find_section_in_macho(secname: &str, base: usize, macho: &goblin::mach::MachO) -> Option<usize> {
    let first_segment_vmaddr = macho
        .segments
        .iter()
        .find(|seg| seg.filesize > 0)
        .map(|seg| seg.vmaddr as usize)?;

    for segment in &macho.segments {
        if let Ok(sections) = segment.sections() {
            for (section, _data) in sections {
                if let Ok(name) = section.name() {
                    if name == secname {
                        // Compute actual address accounting for ASLR slide
                        return Some(base + section.addr as usize - first_segment_vmaddr);
                    }
                }
            }
        }
    }

    None
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;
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
        use chronon_test_support::MockProcess;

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
        use chronon_test_support::MockProcess;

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
        use chronon_test_support::MockProcess;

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

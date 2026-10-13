//! Runtime Search - Find Python runtime address in remote processes and cores.
//!
//! Locates the `PyRuntime` section via /proc/PID/maps (Linux), `mach_vm_region` (macOS),
//! or `link_map` chain (core files).

use std::fs::File;
use std::path::Path;

use crate::{Error, Result};
#[cfg(target_os = "linux")]
use chronon_process::proc_maps::{proc_maps_entries, ProcMapEntry};
use chronon_process::ObjectFormat;
#[cfg(target_os = "macos")]
use chronon_process::RemoteAddress;
use memmap2::Mmap;

/// A Python runtime candidate and the loaded image that owns it.
#[cfg(target_os = "macos")]
pub struct PyRuntimeLocation {
    address: RemoteAddress,
    image_base: RemoteAddress,
}

const PY_RUNTIME_SECTION: &str = "PyRuntime";

// Candidate ordering only. Runtime state determines image identity.
fn python_runtime_name_hint(name: &str) -> bool {
    name.starts_with("python") || name.starts_with("Python") || name.starts_with("libpython")
}

#[cfg(target_os = "macos")]
impl PyRuntimeLocation {
    #[must_use]
    pub const fn address(&self) -> RemoteAddress {
        self.address
    }

    #[must_use]
    pub const fn image_base(&self) -> RemoteAddress {
        self.image_base
    }
}

/// Log process identity, `/proc/PID/status`, `/proc/PID/maps`, and ELF details
/// under target `chronon::runtime::search`. ELF inspection covers each mapped
/// filename that contains `substr`, or the executable if none match.
///
/// Failed reads emit `<unreadable>` placeholders, including after process exit.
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

/// Format ELF file size, type, build ID, sections, `PT_LOAD` and `PT_NOTE`
/// headers, dependencies, and the expected-section result for tracing.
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

    // SAFETY: `file` is valid for the mapping call. This assumes that the
    // executable is not modified in place while the read-only map is alive.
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

fn map_file_readonly(path: &Path, file_kind: &str) -> Result<Mmap> {
    let file = File::open(path).map_err(|e| {
        Error::from(chronon_process::Error::Io(e))
            .with_context(format!("cannot open {file_kind} '{}'", path.display()))
    })?;

    // SAFETY: `file` is valid for the mapping call. This assumes that the
    // mapped file is not modified in place while the read-only map is alive.
    unsafe { Mmap::map(&file) }.map_err(|e| {
        Error::from(chronon_process::Error::Io(e)).with_context(format!(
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
    #[cfg(target_os = "linux")]
    {
        let process = chronon_process::LinuxProcess::without_liveness_check(pid);
        get_py_runtime_address_with_process(&process)
    }

    #[cfg(target_os = "macos")]
    {
        locate_py_runtime(pid).map(|location| location.address().as_usize())
    }
}

/// Find a Python runtime and its exact loaded image.
///
/// # Errors
/// Returns an error if the Python runtime section cannot be located in the process.
#[cfg(target_os = "macos")]
pub fn locate_py_runtime(pid: i32) -> Result<PyRuntimeLocation> {
    tracing::trace!(
        target: "chronon::runtime::search",
        pid,
        "searching for PyRuntime section"
    );

    let process = chronon_process::attach(chronon_process::Pid::from_raw(pid)).map_err(
        |error| match error {
            chronon_process::Error::ProcessNotFound { .. } => error.into(),
            _ => macos_permission_denied(format!("Cannot get task port for PID {pid}")),
        },
    )?;
    if let Some(location) = search_process_maps_macos(pid, &process)? {
        tracing::info!(
            target: "chronon::runtime::search",
            pid,
            runtime_addr = %location.address(),
            image_base = %location.image_base(),
            "selected initialized Python runtime image"
        );
        return Ok(location);
    }

    Err(Error::NotPython(format!(
        "Failed to find the PyRuntime section in process {pid}"
    )))
}

/// Find `PyRuntime` using an existing live Linux process handle.
///
/// # Errors
/// Returns an error if the Python runtime section cannot be located in the process.
#[cfg(target_os = "linux")]
pub fn get_py_runtime_address_with_process(
    process: &chronon_process::LinuxProcess,
) -> Result<usize> {
    use chronon_process::ProcessMemory;

    let pid = process.pid().as_raw();
    tracing::trace!(
        target: "chronon::runtime::search",
        pid,
        "searching for PyRuntime section"
    );
    search_process_maps(pid, process)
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
    use chronon_process::process::corefile::SharedLibrary;

    let (path, avma_range, file_offset, page_size) = match python_lib {
        SharedLibrary::Rendezvous { load_bias, .. } => return Ok(*load_bias),
        SharedLibrary::Mapping {
            path,
            avma_range,
            file_offset,
            page_size,
        } => (path, avma_range, *file_offset, *page_size),
    };

    let segments = collect_load_segments(elf);
    let mapping_size = avma_range.end.saturating_sub(avma_range.start);
    compute_vma_bias_for_mapping_strict_pagesz(
        &segments,
        file_offset,
        avma_range.start,
        mapping_size,
        page_size,
    )
    .ok_or_else(|| {
        Error::InvalidData(format!(
            "Could not correlate Python core mapping 0x{:x}-0x{:x} (file offset 0x{:x}) in '{}' to an ELF PT_LOAD contribution",
            avma_range.start,
            avma_range.end,
            file_offset,
            path.display(),
        ))
    })
}

#[cfg(target_os = "linux")]
/// Find `_PyRuntime` in a core file and return its virtual address.
///
/// Shared `libpython` is checked before the executable. Each file offset is
/// translated through the matching `PT_LOAD` segment.
pub fn get_py_runtime_address_from_core(
    core: &chronon_process::process::corefile::CoreFileProcess,
) -> Result<usize> {
    use goblin::elf::Elf;

    // Try libpython first (shared library builds), then python executable (static builds)
    let find_by = |predicate: fn(&str) -> bool| {
        core.shared_libs().iter().find(move |library| {
            library
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(predicate)
        })
    };
    let python_lib = find_by(crate::startup::lib_name_matches_libpython)
        .or_else(|| find_by(crate::startup::is_python_executable_name))
        .ok_or_else(|| Error::NotPython("Python binary not found in core file link_map".into()))?;

    let python_path = python_lib.path();

    let mmap = map_file_readonly(python_path, "Python binary")?;

    let elf = Elf::parse(&mmap).map_err(|source| {
        Error::from(chronon_process::Error::BinaryParse {
            format: ObjectFormat::Elf,
            path: Some(python_path.to_path_buf()),
            source,
        })
    })?;

    let section = elf
        .section_headers
        .iter()
        .find(|s| {
            elf.shdr_strtab
                .get_at(s.sh_name)
                .is_some_and(crate::startup::is_pyruntime_section_name)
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
        std::io::ErrorKind::NotFound => chronon_process::Error::ProcessNotFound { pid }.into(),
        std::io::ErrorKind::PermissionDenied => chronon_process::Error::permission_denied(format!(
            "Cannot read process memory map file '{maps_file_path}' for PID {pid}: {err}"
        ))
        .into(),
        _ => Error::from(chronon_process::Error::Io(err)).with_context(format!(
            "cannot read process memory map file '{maps_file_path}' for PID {pid}"
        )),
    }
}

#[cfg(target_os = "linux")]
/// Test each plausible mapped image until a live `_PyRuntime` is found.
fn search_process_maps(pid: i32, process: &chronon_process::LinuxProcess) -> Result<usize> {
    use crate::offsets::{probe_debug_offsets, DebugOffsetsError};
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
    // `_PyRuntime` address. The b"xdebugpy" cookie identifies a plausible
    // CPython runtime; a non-null `interpreters_head` selects the initialized
    // load. Skip the others and keep scanning. Mirrors the upstream CPython fix.

    let mut total_entries = 0usize;
    let mut candidates_examined = 0usize;
    let mut unusable_candidates = 0usize;
    let mut uninitialized_candidates = 0usize;
    // A cookie-valid candidate whose CPython version we don't support. Returned
    // only if no live runtime is found, so the attach reports the real version
    // instead of a generic "not Python".
    let mut unsupported_fallback = None;

    let mut entries = proc_maps_entries(&maps_content)
        .map_err(|source| Error::from(chronon_process::Error::ProcMapsParse { source }))?;
    entries.sort_unstable_by_key(|entry| {
        entry
            .path()
            .and_then(|path| path.file_name()?.to_str())
            .is_none_or(|name| !python_runtime_name_hint(name))
    });
    let mut section_offsets: std::collections::HashMap<_, Option<usize>> =
        std::collections::HashMap::new();

    for entry in &entries {
        total_entries += 1;
        if entry.is_special() {
            continue;
        }
        let Some(path) = entry.path() else {
            continue;
        };
        candidates_examined += 1;

        let image = (entry.device, entry.inode, path);
        let candidate = match section_offsets.get(&image) {
            Some(Some(offset)) => entry.address_range.start.checked_add(*offset),
            Some(None) => continue,
            None => match elf_section_load_offset(PY_RUNTIME_SECTION, pid, entry) {
                Ok(computed) => {
                    section_offsets.insert(image, computed);
                    computed.and_then(|offset| entry.address_range.start.checked_add(offset))
                }
                // Verify mapped ELF bytes before scanning an inaccessible image.
                Err(_) if mapped_image_has_elf_header(process, &entries, entry) => {
                    scan_mapping_for_pyruntime_cookie(process, entry)
                }
                Err(e) => {
                    section_offsets.insert(image, None);
                    unusable_candidates += 1;
                    tracing::debug!(
                        target: "chronon::runtime::search",
                        pid, section = PY_RUNTIME_SECTION,
                        path = %path.display(),
                        "candidate image is unreadable ({e}); continuing scan"
                    );
                    continue;
                }
            },
        };
        let Some(candidate) = candidate else {
            continue;
        };
        let addr = RemoteAddress::new(candidate);
        let offsets = match probe_debug_offsets(process, addr) {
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
                    pid, section = PY_RUNTIME_SECTION,
                    runtime_addr = %format!("0x{candidate:x}"),
                    path = %path.display(),
                    "candidate has no usable PyRuntime ({e:?}); continuing scan"
                );
                continue;
            }
        };

        // Only the copy `Py_Initialize` ran for has a non-null `interpreters_head`.
        match crate::read_interpreters_head(process, addr, &offsets) {
            Ok(head) if !head.is_null() => {
                tracing::info!(
                    target: "chronon::runtime::search",
                    pid, section = PY_RUNTIME_SECTION,
                    runtime_addr = %format!("0x{candidate:x}"),
                    path = %path.display(),
                    "selected initialized Python runtime image"
                );
                return Ok(candidate);
            }
            Ok(_) => {
                uninitialized_candidates += 1;
                tracing::debug!(
                    target: "chronon::runtime::search",
                    pid, section = PY_RUNTIME_SECTION,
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
                    pid, section = PY_RUNTIME_SECTION,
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
    if let Some(address) = unsupported_fallback {
        return Ok(address);
    }
    Err(Error::NotPython(format!(
        "Failed to find {PY_RUNTIME_SECTION} section in process {pid} (scanned {total_entries} maps entries, inspected {candidates_examined} file-backed mappings, {unusable_candidates} had no usable PyRuntime, {uninitialized_candidates} had a valid cookie but no live interpreter)"
    )))
}

/// Compute the load-relative offset of `secname` inside an ELF file, or
/// `None` if the section is absent.
#[cfg(target_os = "linux")]
fn elf_section_load_offset(secname: &str, pid: i32, entry: &ProcMapEntry) -> Result<Option<usize>> {
    let path = entry.path().expect("file-backed mapping");
    let file = chronon_process::proc_maps::open_mapped_file(
        pid,
        path,
        entry.address_range.start as u64..entry.address_range.end as u64,
        (entry.device, entry.inode),
    )?;
    // SAFETY: loaded images are immutable while their read-only mapping is used.
    let mmap = unsafe { Mmap::map(&file) }?;
    find_section_in_elf(&mmap, secname, path)
}

#[cfg(target_os = "linux")]
fn mapped_image_has_elf_header<P: chronon_process::ProcessMemory>(
    process: &P,
    maps: &[ProcMapEntry],
    candidate: &ProcMapEntry,
) -> bool {
    candidate.inode != 0
        && candidate.path().is_some()
        && maps.iter().any(|entry| {
            entry.path() == candidate.path()
                && entry.device == candidate.device
                && entry.inode == candidate.inode
                && entry.file_offset == 0
                && entry.permissions.is_readable()
                && process
                    .read_memory(
                        chronon_process::RemoteAddress::new(entry.address_range.start),
                        4,
                    )
                    .is_ok_and(|bytes| bytes == b"\x7fELF")
        })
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
        is_supported_version, PyDebugOffsetsHeader, PyVersion, PY312_DEBUG_OFFSETS_OFFSET,
    };
    use chronon_process::RemoteAddress;

    // offset_of!(_, cookie) is 0 in both structs; keep the subtraction explicit
    // so a future field shuffle still computes the right distance.
    const VERSION_OFF_3_13PLUS: usize = std::mem::offset_of!(PyDebugOffsetsHeader, version)
        - std::mem::offset_of!(PyDebugOffsetsHeader, cookie);
    const VERSION_OFF_3_12PATCHED: usize = std::mem::offset_of!(PyDebugOffsets312, version)
        - std::mem::offset_of!(PyDebugOffsets312, cookie);

    let probe = |version_off: usize| -> Option<PyVersion> {
        let version = PyVersion::from_hex(
            process
                .read_value(RemoteAddress::new(cookie_addr + version_off))
                .ok()?,
        );
        is_supported_version(version).then_some(version)
    };

    // 3.13+ stores its header at offset 0, so the cookie IS the runtime base.
    if let Some(version) = probe(VERSION_OFF_3_13PLUS) {
        if version.minor() != 12 {
            return Some(cookie_addr);
        }
    }
    if probe(VERSION_OFF_3_12PATCHED).is_some_and(|version| version.minor() == 12) {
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

    let elf = Elf::parse(data).map_err(|source| {
        Error::from(chronon_process::Error::BinaryParse {
            format: ObjectFormat::Elf,
            path: Some(elf_file.to_path_buf()),
            source,
        })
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

    let elf_load_addr = load_segment.p_vaddr - (load_segment.p_vaddr % load_segment.p_align.max(1));
    // 64-bit only target: ELF u64 addresses fit in usize
    Ok((section.sh_addr as usize).checked_sub(elf_load_addr as usize))
}

/// Wrap a macOS permission failure with the
/// shared entitlement guidance, so log/cause chains for `task_for_pid` and
/// `mach_vm_read_overwrite` failures all read the same way.
#[cfg(target_os = "macos")]
fn macos_permission_denied(detail: impl std::fmt::Display) -> Error {
    chronon_process::Error::permission_denied(format!(
        "{detail}. This typically requires running as root or having the \
         'com.apple.system-task-ports' entitlement."
    ))
    .into()
}

#[cfg(target_os = "macos")]
/// Test mapped Mach-O images until a live `_PyRuntime` is found.
fn search_process_maps_macos(
    pid: i32,
    process: &chronon_process::Process,
) -> Result<Option<PyRuntimeLocation>> {
    use crate::offsets::{probe_debug_offsets, DebugOffsetsError};
    use mach2::kern_return::{KERN_INVALID_ADDRESS, KERN_SUCCESS};
    use mach2::vm::mach_vm_read_overwrite;
    use mach2::vm_types::mach_vm_size_t;
    use std::ops::ControlFlow;

    let task = process.task_port();
    let mut candidates = Vec::new();
    let _ = chronon_process::process::macos::for_each_mapped_region(pid, task, |region| {
        if region.is_readable() && region.is_executable() {
            candidates.push((
                !python_runtime_name_hint(region.filename()),
                region.address,
                region.path.to_owned(),
            ));
        }
        ControlFlow::<()>::Continue(())
    })?;
    candidates.sort_unstable_by_key(|(fallback, ..)| *fallback);

    let mut header_reads_denied = 0usize;
    let mut header_reads_succeeded = 0usize;
    let mut unsupported_fallback = None;

    for (_, image_base, path) in candidates {
        // Validate this region is the actual Mach-O __TEXT base by checking
        // for the MH_MAGIC_64 header. On macOS arm64, dyld may create small
        // branch island/stub pages associated with a library that are NOT the
        // __TEXT segment. Using a stub address as the ASLR base corrupts the
        // slide computation and produces wrong section addresses.

        let mut magic_bytes = [0u8; 4];
        let mut read_size: mach_vm_size_t = 0;
        // SAFETY: `magic_bytes` is writable for four bytes. `read_size` is a
        // valid output pointer, and `task` came from the inspected process.
        let kr = unsafe {
            mach_vm_read_overwrite(
                task.raw(),
                image_base,
                4,
                magic_bytes.as_mut_ptr() as u64,
                &raw mut read_size,
            )
        };
        // An image can disappear between enumeration and reading its header.
        if kr == KERN_INVALID_ADDRESS {
            continue;
        }
        if kr != KERN_SUCCESS {
            header_reads_denied += 1;
            continue;
        }
        header_reads_succeeded += 1;
        let magic = u32::from_le_bytes(magic_bytes);
        let is_macho_header = read_size == 4
            && (magic == goblin::mach::header::MH_MAGIC_64
                || magic == goblin::mach::header::MH_MAGIC);
        if !is_macho_header {
            continue;
        }

        match search_macho_file(PY_RUNTIME_SECTION, Path::new(&path), image_base as usize) {
            Ok(Some(candidate)) => {
                let location = PyRuntimeLocation {
                    address: RemoteAddress::new(candidate),
                    image_base: RemoteAddress::new(image_base as usize),
                };
                let offsets = match probe_debug_offsets(process, location.address()) {
                    Ok((offsets, _variant)) => offsets,
                    Err(DebugOffsetsError::UnsupportedVersion { .. }) => {
                        unsupported_fallback.get_or_insert(location);
                        continue;
                    }
                    Err(DebugOffsetsError::Read(error)) if error.is_permission_denied() => {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::debug!(
                            target: "chronon::runtime::search",
                            pid,
                            runtime_addr = %location.address(),
                            path = %path,
                            "candidate has no usable PyRuntime ({error:?}); continuing scan"
                        );
                        continue;
                    }
                };
                match crate::read_interpreters_head(process, location.address(), &offsets) {
                    Ok(head) if !head.is_null() => return Ok(Some(location)),
                    Ok(_) => {
                        tracing::debug!(
                            target: "chronon::runtime::search",
                            pid,
                            runtime_addr = %location.address(),
                            path = %path,
                            "candidate has no live interpreter (uninitialised duplicate); continuing scan"
                        );
                    }
                    Err(error) if error.is_permission_denied() => return Err(error),
                    Err(_) => {}
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::trace!(
                    target: "chronon::runtime::search",
                    pid,
                    path = %path,
                    %error,
                    "mapped image could not be inspected; continuing scan"
                );
            }
        }
    }

    if header_reads_denied > 0 && header_reads_succeeded == 0 {
        return Err(macos_permission_denied(format!(
            "Cannot read memory from PID {pid} via mach_vm_read_overwrite \
             ({header_reads_denied} image header read(s) denied by the kernel)"
        )));
    }
    Ok(unsupported_fallback)
}

#[cfg(target_os = "macos")]
fn search_macho_file(secname: &str, path: &Path, base: usize) -> Result<Option<usize>> {
    use goblin::mach::{Mach, MachO};
    let mmap = map_file_readonly(path, "binary file")?;

    let mach = Mach::parse(&mmap).map_err(|source| {
        Error::from(chronon_process::Error::BinaryParse {
            format: ObjectFormat::MachO,
            path: Some(path.to_path_buf()),
            source,
        })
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
                let arch = arch.map_err(|source| {
                    Error::from(chronon_process::Error::BinaryParse {
                        format: ObjectFormat::FatMachO,
                        path: Some(path.to_path_buf()),
                        source,
                    })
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
                    let macho = MachO::parse(data, 0).map_err(|source| {
                        Error::from(chronon_process::Error::BinaryParse {
                            format: ObjectFormat::MachOSlice,
                            path: Some(path.to_path_buf()),
                            source,
                        })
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

    #[test]
    fn elf_section_offset_handles_zero_alignment_and_underflow() {
        use goblin::elf::{program_header::PT_LOAD, Elf};
        let path = std::env::current_exe().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let elf = Elf::parse(&bytes).unwrap();
        assert!(elf.is_64);
        let load = elf
            .program_headers
            .iter()
            .position(|p| p.p_type == PT_LOAD)
            .unwrap();
        let section = elf
            .section_headers
            .iter()
            .position(|s| elf.shdr_strtab.get_at(s.sh_name) == Some(".text"))
            .unwrap();
        let expected = elf.section_headers[section].sh_addr - elf.program_headers[load].p_vaddr;
        let ph = elf.header.e_phoff as usize + load * elf.header.e_phentsize as usize;
        let sh = elf.header.e_shoff as usize + section * elf.header.e_shentsize as usize;
        // ELF64 field offsets: p_align=48, p_vaddr=16, sh_addr=16.
        bytes[ph + 48..ph + 56].fill(0);
        assert_eq!(
            find_section_in_elf(&bytes, "text", &path).unwrap(),
            Some(expected as usize)
        );
        // Limit e_phnum to the first load segment, excluding dynamic-table address lookups.
        bytes[56..58].copy_from_slice(&((load + 1) as u16).to_ne_bytes());
        bytes[ph + 16..ph + 24].copy_from_slice(&1_u64.to_ne_bytes());
        bytes[sh + 16..sh + 24].fill(0);
        assert_eq!(find_section_in_elf(&bytes, "text", &path).unwrap(), None);
    }

    #[test]
    fn mapped_fallback_requires_matching_elf_header() {
        let process = chronon_test_support::MockProcess::new(1);
        let header = proc_maps_entries("1000-2000 r--p 0 08:01 42 /python").unwrap();
        let data = proc_maps_entries("2000-3000 rw-p 1000 08:01 42 /python").unwrap();
        process.set_memory(0x1000, b"data");
        assert!(!mapped_image_has_elf_header(&process, &header, &data[0]));
        process.set_memory(0x1000, b"\x7fELF");
        assert!(mapped_image_has_elf_header(&process, &header, &data[0]));
        let other = proc_maps_entries("2000-3000 rw-p 1000 08:01 42 /other").unwrap();
        assert!(!mapped_image_has_elf_header(&process, &header, &other[0]));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_pyruntime_base_from_cookie_hit_upstream_3_13plus_returns_cookie_addr() {
        // 3.13+ layout: header sits at offset 0, so cookie addr IS runtime base.
        use crate::offsets::{PyDebugOffsetsHeader, PY_DEBUG_COOKIE};
        use chronon_test_support::MockProcess;

        let header = PyDebugOffsetsHeader {
            cookie: *PY_DEBUG_COOKIE,
            version: crate::offsets::PyVersion::new(3, 14).hex(),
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
        offsets.version = crate::offsets::PyVersion::new(3, 12).hex();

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
            version: crate::offsets::PyVersion::new(3, 11).hex(),
        };
        let mock = MockProcess::new(1);
        let cookie_addr: usize = 0x7000_0000_0000;
        mock.set_memory(cookie_addr, bytemuck::bytes_of(&header));

        assert_eq!(pyruntime_base_from_cookie_hit(&mock, cookie_addr), None);
    }
}

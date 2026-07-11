//! Code Object Parsing - Reading Python Function Metadata.
//!
//! `PyCodeObject` contains function name, filename, and linetable (PEP 626 format).
//! In free-threaded Python, each thread may have its own bytecode copy via `co_tlbc`.

use crate::cache::CachedCodeMetadata;
use crate::stats::SampleErrorKind;
use crate::unwinder::{ControllerState, NativeState, RemoteUnwinder};
use crate::ProcessMemory;
use chronon_process::capture::ThreadCapture;
use chronon_process::debug_log;
use chronon_process::{Error, ErrorContext, RemoteAddress, Result};
pub use chronon_python_engine::objects::code::parse_linetable;
use chronon_python_engine::objects::reading::{read_py_bytes_raw, read_py_str_raw};
use chronon_python_engine::objects::remote::RemoteCodeObject;
use chronon_python_engine::{CodeObjectAddr, FrameInfo, LocationInfo, TLBCIndex};

/// Specific error types for TLBC operations.
#[derive(Debug)]
enum TlbcError {
    /// `co_tlbc` field or array pointer is NULL
    NullPointer,
    /// TLBC array size is invalid (<=0 or too large)
    InvalidSize,
    /// Failed to read code object
    CodeObjectRead,
    /// Failed to read memory
    MemoryRead,
    /// Failed to parse data
    ParseError,
}

/// Get the TLBC bytecode address for a given code object and `tlbc_index`.
/// Handles the TLBC cache lookup and population for free-threaded builds.
fn get_tlbc_bytecode_addr<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    code_addr: CodeObjectAddr,
    tlbc_index: TLBCIndex,
) -> Option<RemoteAddress> {
    debug_assert!(unwinder.runtime.is_free_threaded());
    debug_assert!(tlbc_index.is_thread_local());

    let current_generation = unwinder.tlbc_generation;
    let tlbc_idx_usize = tlbc_index.as_usize();

    if let Some(cache) = unwinder.tlbc_cache_mut() {
        if let Some(entry) = cache.get(code_addr, current_generation) {
            return entry.get(tlbc_idx_usize);
        }
    }

    let (tlbc_array, tlbc_size) = match read_tlbc_array(unwinder, code_addr) {
        Ok(result) => result,
        Err(e) => {
            debug_log!("TLBC lookup failed", "TLBC lookup failed: {:?}", e);
            if unwinder.debug_config.collect_stats {
                unwinder.stats.tlbc_lookup_failures += 1;
            }
            let code_addr_raw = code_addr.as_usize();
            match e {
                TlbcError::NullPointer => {
                    unwinder.stats.error_stats.record_with_log(
                        SampleErrorKind::CodeObjectTlbcNull,
                        || format!("TLBC array pointer is NULL for code object 0x{code_addr_raw:x} (tlbc_idx={tlbc_idx_usize})"),
                    );
                }
                TlbcError::InvalidSize => {
                    unwinder
                        .stats
                        .error_stats
                        .record_with_log(SampleErrorKind::CodeObjectTlbcInvalidSize, || {
                            format!("TLBC array size invalid for code object 0x{code_addr_raw:x}")
                        });
                }
                TlbcError::CodeObjectRead | TlbcError::MemoryRead | TlbcError::ParseError => {
                    unwinder
                        .stats
                        .error_stats
                        .record_with_log(SampleErrorKind::CodeObjectReadFailure, || {
                            format!("TLBC lookup failed for code object 0x{code_addr_raw:x}: {e:?}")
                        });
                }
            }
            return None;
        }
    };

    let result = tlbc_array
        .get(tlbc_idx_usize)
        .copied()
        .filter(|addr| !addr.is_null());

    if let Some(cache) = unwinder.tlbc_cache_mut() {
        cache.insert(
            code_addr,
            crate::cache::TLBCCacheEntry {
                tlbc_array,
                tlbc_array_size: tlbc_size,
                generation: current_generation,
            },
        );
    }

    result
}

/// Read the TLBC array for a code object from remote memory.
/// Returns (array of bytecode addresses, array size).
fn read_tlbc_array<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &RemoteUnwinder<P, C, S, N>,
    code_addr: CodeObjectAddr,
) -> std::result::Result<(Vec<RemoteAddress>, usize), TlbcError> {
    let code_object = RemoteCodeObject::read(&unwinder.handle, code_addr, &unwinder.debug_offsets)
        .map_err(|_| TlbcError::CodeObjectRead)?;

    let tlbc_field_addr = code_object.addr_co_tlbc();
    if tlbc_field_addr.is_null() {
        return Err(TlbcError::NullPointer);
    }

    let tlbc_array_ptr = unwinder
        .handle
        .read_ptr(tlbc_field_addr)
        .map_err(|_| TlbcError::MemoryRead)?;

    if tlbc_array_ptr.is_null() {
        return Err(TlbcError::NullPointer);
    }

    let size_bytes = unwinder
        .handle
        .read_memory(tlbc_array_ptr, std::mem::size_of::<isize>())
        .map_err(|_| TlbcError::MemoryRead)?;

    let tlbc_size: isize = isize::from_ne_bytes(
        size_bytes
            .as_slice()
            .try_into()
            .map_err(|_| TlbcError::ParseError)?,
    );
    // tlbc_size <= 0 is checked first, short-circuiting the as usize
    if tlbc_size <= 0 || tlbc_size as usize > crate::cache::MAX_TLBC_SIZE {
        return Err(TlbcError::InvalidSize);
    }
    let tlbc_size = tlbc_size as usize;

    let ptr_size = std::mem::size_of::<usize>();
    let total_size = std::mem::size_of::<isize>() + tlbc_size * ptr_size;

    let tlbc_data = unwinder
        .handle
        .read_memory(tlbc_array_ptr, total_size)
        .map_err(|_| TlbcError::MemoryRead)?;

    let entries_start = std::mem::size_of::<isize>();
    let tlbc_array: Vec<RemoteAddress> = (0..tlbc_size)
        .map(|i| {
            let offset = entries_start + i * ptr_size;
            if offset + ptr_size <= tlbc_data.len() {
                tlbc_data[offset..offset + ptr_size]
                    .try_into()
                    .map(|bytes| RemoteAddress::new(usize::from_ne_bytes(bytes)))
                    .unwrap_or(RemoteAddress::NULL)
            } else {
                RemoteAddress::NULL
            }
        })
        .collect();

    Ok((tlbc_array, tlbc_size))
}

/// Return the name of the first field containing an interior NUL byte, if any.
fn nul_tainted_field(qualname: &str, filename: &str) -> Option<&'static str> {
    match (qualname.contains('\0'), filename.contains('\0')) {
        (true, _) => Some("qualname"),
        (_, true) => Some("filename"),
        _ => None,
    }
}

/// Read code object metadata from memory and cache it.
///
/// This helper function handles the cache lookup and population for code object
/// metadata (function name, filename, linetable, etc.). If the metadata is
/// already cached, it returns the cached version. Otherwise, it reads from
/// remote memory, caches the result, and returns it.
fn get_or_read_code_metadata<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    cache_key: usize,
    real_address: CodeObjectAddr,
) -> Result<CachedCodeMetadata> {
    if let Some(cached) = unwinder.code_object_cache_mut().get(cache_key).cloned() {
        return Ok(cached);
    }

    let code_object =
        RemoteCodeObject::read(&unwinder.handle, real_address, &unwinder.debug_offsets)
            .with_context(|| {
                format!(
                    "failed to read code object at 0x{:x}",
                    real_address.as_usize()
                )
            })?;

    let qualname_addr = code_object.qualname();
    let func = read_py_str_raw(
        &unwinder.handle,
        &unwinder.debug_offsets,
        qualname_addr,
        1024,
    )
    .with_context(|| {
        format!(
            "failed to read function name from code object at 0x{:x}",
            real_address.as_usize()
        )
    })?;

    let filename_addr = code_object.filename();
    let file = read_py_str_raw(
        &unwinder.handle,
        &unwinder.debug_offsets,
        filename_addr,
        1024,
    )
    .with_context(|| {
        format!(
            "failed to read filename from code object at 0x{:x}",
            real_address.as_usize()
        )
    })?;

    let linetable_addr = code_object.linetable();
    let linetable = read_py_bytes_raw(
        &unwinder.handle,
        &unwinder.debug_offsets,
        linetable_addr,
        4096,
    )
    .with_context(|| {
        format!(
            "failed to read linetable from code object at 0x{:x}",
            real_address.as_usize()
        )
    })?;

    // A torn or transient code object can leave co_qualname/co_filename pointing at
    // arbitrary memory that still decodes as a valid PyUnicode (garbage CJK glyphs,
    // interior NULs). Real qualnames and filenames never contain an interior NUL, so
    // treat one as proof the read was torn and reject the whole sample rather than
    // letting the garbage frame into the profile.
    if let Some(field) = nul_tainted_field(&func, &file) {
        return Err(Error::RuntimeError(format!(
            "code object at 0x{:x} has NUL byte in {field}; rejecting torn read",
            real_address.as_usize()
        )));
    }

    let first_lineno = code_object.firstlineno();
    let addr_code_adaptive = code_object.addr_code_adaptive();
    let basename_start = memchr::memrchr(b'/', file.as_bytes()).map_or(0, |i| (i + 1) as u16);

    let new_meta = CachedCodeMetadata {
        func_name: func.into(),
        file_name: file.into(),
        basename_start,
        first_lineno,
        linetable: linetable.into(),
        addr_code_adaptive,
    };

    unwinder
        .code_object_cache_mut()
        .insert(cache_key, new_meta.clone());

    Ok(new_meta)
}

/// Calculate the bytecode address offset for line table lookup.
///
/// For free-threaded builds with thread-local bytecode, this function looks up
/// the TLBC bytecode address. Otherwise, it uses the main code adaptive address.
fn calculate_bytecode_offset<
    P: ProcessMemory,
    C: ThreadCapture,
    S: ControllerState,
    N: NativeState,
>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    real_address: CodeObjectAddr,
    instruction_pointer: RemoteAddress,
    tlbc_index: TLBCIndex,
    addr_code_adaptive: RemoteAddress,
) -> isize {
    if unwinder.runtime.is_free_threaded() && tlbc_index.is_thread_local() {
        let code_obj_addr = CodeObjectAddr::from_remote(real_address.as_remote());
        let tlbc_bytecode_addr = get_tlbc_bytecode_addr(unwinder, code_obj_addr, tlbc_index);

        if let Some(bytecode_addr) = tlbc_bytecode_addr {
            debug_log!(
                "TLBC bytecode resolved",
                "calculate_bytecode_offset: using TLBC bytecode at {} for tlbc_index={}",
                bytecode_addr,
                tlbc_index
            );
            (instruction_pointer - bytecode_addr).as_instruction_offset()
        } else {
            debug_log!(
                "TLBC fallback to main bytecode",
                "calculate_bytecode_offset: TLBC lookup failed, falling back to main bytecode"
            );
            (instruction_pointer - addr_code_adaptive).as_instruction_offset()
        }
    } else {
        (instruction_pointer - addr_code_adaptive).as_instruction_offset()
    }
}

/// Parse a code object from remote memory and extract frame information.
///
/// # Errors
/// Returns an error if reading the code object or its fields from remote memory fails.
pub fn parse_code_object<P: ProcessMemory, C: ThreadCapture, S: ControllerState, N: NativeState>(
    unwinder: &mut RemoteUnwinder<P, C, S, N>,
    address: CodeObjectAddr,
    instruction_pointer: RemoteAddress,
    tlbc_index: TLBCIndex,
    is_entry: bool,
) -> Result<FrameInfo> {
    debug_log!(
        "Code object parse start",
        "parse_code_object: address={:#x}, instruction_pointer={:#x}, tlbc_index={}",
        address,
        instruction_pointer,
        tlbc_index
    );

    // In free-threaded builds, code object addresses have low bit set as immortal flag
    let real_address = unwinder.runtime.normalize_code_addr(address);

    let meta =
        get_or_read_code_metadata(unwinder, address.as_usize(), real_address).inspect_err(|e| {
            let raw = address.as_usize();
            let real = real_address;
            unwinder
                .stats
                .error_stats
                .record_with_log(SampleErrorKind::CodeObjectReadFailure, || {
                    format!("code object read failed for 0x{raw:x} (normalized 0x{real:x}): {e}")
                });
        })?;

    // Calculate bytecode offset for line table lookup (division by 2 converts byte offset
    // to instruction offset since Python 3.11+ uses 16-bit instruction words)
    let addrq = calculate_bytecode_offset(
        unwinder,
        real_address,
        instruction_pointer,
        tlbc_index,
        meta.addr_code_adaptive,
    );

    debug_log!(
        "Bytecode offset calculated",
        "parse_code_object: addrq={} (ip={:#x}, addr_code_adaptive={:#x})",
        addrq,
        instruction_pointer,
        meta.addr_code_adaptive
    );

    // addrq is a bytecode offset (instruction_pointer - code_base) which is non-negative
    // in normal operation, but the subtraction returns isize for safety.
    let addrq_usize = addrq as usize;

    let location = if let Some(cached_info) = unwinder
        .code_object_cache_mut()
        .get_location(address.as_usize(), addrq_usize)
    {
        *cached_info
    } else {
        let mut info = LocationInfo::default();
        let ok = parse_linetable(addrq_usize, &meta.linetable, meta.first_lineno, &mut info);
        debug_log!(
            "Line table parse result",
            "parse_code_object: parse_linetable {}",
            if ok { "succeeded" } else { "failed" }
        );

        if !ok {
            info.lineno = -1;
            info.end_lineno = -1;
            info.column = -1;
            info.end_column = -1;
        }

        let location = info;

        unwinder
            .code_object_cache_mut()
            .insert_location(address.as_usize(), addrq_usize, location);

        location
    };

    let opcode_obj = if unwinder.python_config.opcodes {
        match unwinder.handle.read_memory(instruction_pointer, 2) {
            Ok(data) => {
                let instruction_word = u16::from_ne_bytes([data[0], data[1]]);
                // Opcode is in low byte, high byte contains inline cache/operand data
                Some((instruction_word & 0xFF) as u8)
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let tuple = FrameInfo {
        file_name: meta.file_name.clone(),
        location,
        func_name: meta.func_name.clone(),
        opcode: opcode_obj,
        is_entry,
        basename_start: meta.basename_start,
    };

    debug_log!(
        "Code object parsed",
        "parse_code_object: returning FrameInfo - file='{}', func='{}', lineno={}",
        tuple.file_name,
        tuple.func_name,
        tuple.location.lineno
    );

    Ok(tuple)
}

#[cfg(test)]
mod tests {
    use super::nul_tainted_field;

    #[test]
    fn clean_ascii_names_are_accepted() {
        assert_eq!(nul_tainted_field("MyClass.method", "/app/foo.py"), None);
    }

    #[test]
    fn non_ascii_unicode_names_are_accepted() {
        // Python 3 allows Unicode identifiers and non-ASCII paths, so CJK glyphs
        // alone must not trip the guard.
        assert_eq!(nul_tainted_field("计算.方法", "/项目/模块.py"), None);
    }

    #[test]
    fn nul_in_qualname_is_rejected() {
        assert_eq!(
            nul_tainted_field("good\0garbage", "/app/foo.py"),
            Some("qualname")
        );
    }

    #[test]
    fn nul_in_filename_is_rejected() {
        assert_eq!(
            nul_tainted_field("method", "/app/\0\u{4e16}.py"),
            Some("filename")
        );
    }

    #[test]
    fn qualname_takes_precedence_when_both_tainted() {
        assert_eq!(nul_tainted_field("a\0b", "c\0d"), Some("qualname"));
    }
}

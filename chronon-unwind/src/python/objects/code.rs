//! Code Object Parsing - Reading Python Function Metadata.
//!
//! `PyCodeObject` contains function name, filename, and linetable (PEP 626 format).
//! In free-threaded Python, each thread may have its own bytecode copy via `co_tlbc`.

use crate::stats::SampleErrorKind;
use crate::unwinder::RemoteUnwinder;
use crate::ProcessMemory;
use crate::{Error, ErrorContext, Result};
use chronon_process::capture::ThreadCapture;
use chronon_process::debug_log;
use chronon_process::RemoteAddress;
use chronon_python_engine::intern::{CodeId, CodeMeta, CodeTable};
use chronon_python_engine::objects::code::parse_linetable;
use chronon_python_engine::objects::remote::{RemoteCodeObject, TlbcArrayError};
use chronon_python_engine::objects::{read_py_bytes_raw, read_py_unicode_raw};
use chronon_python_engine::{CodeObjectAddr, FrameInfo, LocationInfo, TLBCIndex};

/// Specific error types for TLBC operations.
/// Failure while reading a free-threaded code object's TLBC array.
#[derive(Debug, thiserror::Error)]
enum TlbcError {
    #[error("failed to read code object")]
    CodeObjectRead(#[source] Error),
    #[error(transparent)]
    Array(#[from] TlbcArrayError),
}

#[derive(Debug, thiserror::Error)]
#[error("code object at 0x{address:x} contains an interior NUL in {field}")]
struct TornCodeObject {
    address: usize,
    field: &'static str,
}

/// Get the TLBC bytecode address for a given code object and `tlbc_index`.
/// Handles the TLBC cache lookup and population for free-threaded builds.
///
/// Failure is counted and returns `None`, which makes the caller use the main
/// adaptive bytecode address.
fn get_tlbc_bytecode_addr<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    code_addr: CodeObjectAddr,
    tlbc_index: TLBCIndex,
) -> Option<RemoteAddress> {
    debug_assert!(unwinder.core.runtime.is_free_threaded());
    debug_assert!(tlbc_index.is_thread_local());

    let current_generation = unwinder.tlbc_generation();
    let tlbc_idx_usize = tlbc_index.as_usize();

    if let Some(cache) = unwinder.tlbc_cache_mut() {
        if let Some(entry) = cache.get(code_addr, current_generation) {
            return entry.get(tlbc_index);
        }
    }

    let tlbc_array = match read_tlbc_array(unwinder, code_addr) {
        Ok(result) => result,
        Err(e) => {
            debug_log!("TLBC lookup failed", "TLBC lookup failed: {:?}", e);
            if unwinder.core.collect_stats {
                unwinder.core.stats.tlbc_lookup_failures += 1;
            }
            match e {
                TlbcError::Array(TlbcArrayError::Unavailable) => {
                    unwinder
                        .core
                        .record_sample_error(SampleErrorKind::CodeObjectTlbcNull);
                }
                TlbcError::Array(TlbcArrayError::InvalidSize) => {
                    unwinder
                        .core
                        .record_sample_error(SampleErrorKind::CodeObjectTlbcInvalidSize);
                }
                TlbcError::CodeObjectRead(_) | TlbcError::Array(TlbcArrayError::Read(_)) => {
                    unwinder
                        .core
                        .record_sample_error(SampleErrorKind::CodeObjectReadFailure);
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
                generation: current_generation,
            },
        );
    }

    result
}

/// Read the TLBC array for a code object from remote memory.
fn read_tlbc_array<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &RemoteUnwinder<P, C, S>,
    code_addr: CodeObjectAddr,
) -> std::result::Result<Vec<RemoteAddress>, TlbcError> {
    let code_object = RemoteCodeObject::read(
        &unwinder.core.handle,
        code_addr,
        &unwinder.core.debug_offsets,
    )
    .map_err(|error| TlbcError::CodeObjectRead(error.into()))?;

    code_object
        .read_tlbc_array(&unwinder.core.handle, crate::cache::MAX_TLBC_SIZE)
        .map_err(TlbcError::from)
}

/// Return the name of the first field containing an interior NUL byte, if any.
fn nul_tainted_field(qualname: &str, filename: &str) -> Option<&'static str> {
    match (qualname.contains('\0'), filename.contains('\0')) {
        (true, _) => Some("qualname"),
        (_, true) => Some("filename"),
        _ => None,
    }
}

/// Read and intern code metadata, using TLBC for the current thread when valid.
fn code_id_for<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    cache_key: CodeObjectAddr,
    real_address: CodeObjectAddr,
) -> Result<CodeId> {
    // Keep the original tagged address as the cache key. Use the normalized
    // address only for remote reads.
    if let Some(id) = unwinder.core.caches.code_table_mut().lookup(cache_key) {
        return Ok(id);
    }

    let code_object = RemoteCodeObject::read(
        &unwinder.core.handle,
        real_address,
        &unwinder.core.debug_offsets,
    )
    .with_context(|| {
        format!(
            "failed to read code object at 0x{:x}",
            real_address.as_usize()
        )
    })?;

    let qualname_addr = code_object.qualname()?;
    let func = read_py_unicode_raw(
        &unwinder.core.handle,
        &unwinder.core.debug_offsets,
        qualname_addr,
        1024,
    )
    .with_context(|| {
        format!(
            "failed to read function name from code object at 0x{:x}",
            real_address.as_usize()
        )
    })?;

    let filename_addr = code_object.filename()?;
    let file = read_py_unicode_raw(
        &unwinder.core.handle,
        &unwinder.core.debug_offsets,
        filename_addr,
        1024,
    )
    .with_context(|| {
        format!(
            "failed to read filename from code object at 0x{:x}",
            real_address.as_usize()
        )
    })?;

    let linetable_addr = code_object.linetable()?;
    let linetable = read_py_bytes_raw(
        &unwinder.core.handle,
        &unwinder.core.debug_offsets,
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
        return Err(Error::InvalidPythonStructure {
            structure: "code object",
            source: Box::new(TornCodeObject {
                address: real_address.as_usize(),
                field,
            }),
        });
    }

    let first_lineno = code_object.firstlineno()?;
    let addr_code_adaptive = code_object.addr_code_adaptive()?;
    let (interner, code_table) = unwinder.core.caches.intern_state_mut();
    let file_name = interner.intern(&file)?;
    let meta = CodeMeta {
        func_name: interner.intern(&func)?,
        file_name,
        basename_start: u32::try_from(chronon_process::basename_start(&file)).unwrap_or(u32::MAX),
        first_lineno,
        linetable: linetable.into(),
        addr_code_adaptive,
    };

    Ok(code_table.insert(cache_key, meta)?)
}

/// Calculate the bytecode address offset for line table lookup.
///
/// For free-threaded builds with thread-local bytecode, this function looks up
/// the TLBC bytecode address. Otherwise, it uses the main code adaptive address.
fn calculate_bytecode_offset<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    real_address: CodeObjectAddr,
    instruction_pointer: RemoteAddress,
    tlbc_index: TLBCIndex,
    addr_code_adaptive: RemoteAddress,
) -> Result<isize> {
    if unwinder.core.runtime.is_free_threaded() && tlbc_index.is_thread_local() {
        let tlbc_bytecode_addr = get_tlbc_bytecode_addr(unwinder, real_address, tlbc_index);

        if let Some(bytecode_addr) = tlbc_bytecode_addr {
            debug_log!(
                "TLBC bytecode resolved",
                "calculate_bytecode_offset: using TLBC bytecode at {} for tlbc_index={}",
                bytecode_addr,
                tlbc_index
            );
            isize::try_from(instruction_pointer.instruction_offset_from(bytecode_addr))
        } else {
            debug_log!(
                "TLBC fallback to main bytecode",
                "calculate_bytecode_offset: TLBC lookup failed, falling back to main bytecode"
            );
            isize::try_from(instruction_pointer.instruction_offset_from(addr_code_adaptive))
        }
    } else {
        isize::try_from(instruction_pointer.instruction_offset_from(addr_code_adaptive))
    }
    .map_err(|_| Error::InvalidData("bytecode instruction offset exceeds isize".to_string()))
}

fn code_location(
    code_table: &mut CodeTable,
    code_id: CodeId,
    bytecode_offset: usize,
) -> Result<LocationInfo> {
    if let Some(cached_info) = code_table.get_location(code_id, bytecode_offset) {
        return Ok(*cached_info);
    }

    let meta = code_table
        .meta(code_id)
        .ok_or_else(|| Error::InvalidData("code metadata handle is no longer valid".into()))?;
    let parsed = parse_linetable(bytecode_offset, &meta.linetable, meta.first_lineno);
    debug_log!(
        "Line table parse result",
        "parse_code_object: parse_linetable {}",
        if parsed.is_some() {
            "succeeded"
        } else {
            "failed"
        }
    );

    let info = parsed.unwrap_or(LocationInfo {
        lineno: -1,
        end_lineno: -1,
        column: -1,
        end_column: -1,
    });
    code_table.insert_location(code_id, bytecode_offset, info);
    Ok(info)
}

/// Parse a code object from remote memory and extract frame information.
///
/// # Errors
/// Returns an error if reading the code object or its fields from remote memory fails.
pub(in crate::python) fn parse_code_object<P: ProcessMemory, C: ThreadCapture, S>(
    unwinder: &mut RemoteUnwinder<P, C, S>,
    address: CodeObjectAddr,
    instruction_pointer: RemoteAddress,
    tlbc_index: TLBCIndex,
) -> Result<FrameInfo> {
    debug_log!(
        "Code object parse start",
        "parse_code_object: address={:#x}, instruction_pointer={:#x}, tlbc_index={}",
        address,
        instruction_pointer,
        tlbc_index
    );

    // In free-threaded builds, code object addresses have low bit set as immortal flag
    let real_address = unwinder.core.runtime.normalize_code_addr(address);

    let code_id = code_id_for(unwinder, address, real_address).inspect_err(|_| {
        unwinder
            .core
            .record_sample_error(SampleErrorKind::CodeObjectReadFailure);
    })?;
    let addr_code_adaptive = unwinder
        .core
        .caches
        .code_table()
        .meta(code_id)
        .ok_or_else(|| Error::InvalidData("code metadata handle is no longer valid".into()))?
        .addr_code_adaptive;

    // Calculate bytecode offset for line table lookup (division by 2 converts byte offset
    // to instruction offset since Python 3.11+ uses 16-bit instruction words)
    let addrq = calculate_bytecode_offset(
        unwinder,
        real_address,
        instruction_pointer,
        tlbc_index,
        addr_code_adaptive,
    )?;

    debug_log!(
        "Bytecode offset calculated",
        "parse_code_object: addrq={} (ip={:#x}, addr_code_adaptive={:#x})",
        addrq,
        instruction_pointer,
        addr_code_adaptive
    );

    // addrq is a bytecode offset (instruction_pointer - code_base) which is non-negative
    // in normal operation, but the subtraction returns isize for safety.
    // A valid instruction pointer is at or above its bytecode base. A malformed
    // negative result casts outside the table and produces an unknown location.
    let addrq_usize = addrq as usize;

    let location = code_location(unwinder.core.caches.code_table_mut(), code_id, addrq_usize)?;

    let opcode_obj = if unwinder.core.python_config.opcodes {
        // Opcode is in low byte, high byte contains inline cache/operand data
        unwinder
            .core
            .handle
            .read_value::<u16>(instruction_pointer)
            .ok()
            .map(|instruction_word| (instruction_word & 0xFF) as u8)
    } else {
        None
    };

    let interner = unwinder.core.caches.interner();
    let meta = unwinder
        .core
        .caches
        .code_table()
        .meta(code_id)
        .ok_or_else(|| Error::InvalidData("code metadata handle is no longer valid".into()))?;
    let tuple = FrameInfo {
        file_name: interner.resolve_rc(meta.file_name).ok_or_else(|| {
            Error::InvalidData("code metadata string handle is no longer valid".into())
        })?,
        location,
        func_name: interner.resolve_rc(meta.func_name).ok_or_else(|| {
            Error::InvalidData("code metadata string handle is no longer valid".into())
        })?,
        opcode: opcode_obj,
        entry_frame: Default::default(),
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
    use super::{calculate_bytecode_offset, nul_tainted_field};
    use crate::stats::SampleErrorKind;
    use crate::unwinder::{NoNativeCapture, RemoteUnwinder};
    use chronon_process::RemoteAddress;
    use chronon_python_engine::{CodeObjectAddr, TLBCIndex};
    use chronon_test_support::MockProcess;

    fn free_threaded_unwinder(
        tlbc_array: Option<&[usize]>,
    ) -> RemoteUnwinder<MockProcess, NoNativeCapture> {
        let process = MockProcess::new(1);
        let code_address = 0x3000usize;
        let array_address = 0x4000usize;
        let mut code = vec![0; 4096];
        let pointer = tlbc_array.map_or(0, |_| array_address);
        code[16..16 + std::mem::size_of::<usize>()].copy_from_slice(&pointer.to_ne_bytes());
        process.set_memory(code_address, &code);

        if let Some(entries) = tlbc_array {
            let mut bytes =
                Vec::with_capacity(std::mem::size_of::<isize>() + std::mem::size_of_val(entries));
            bytes.extend_from_slice(&(entries.len() as isize).to_ne_bytes());
            for entry in entries {
                bytes.extend_from_slice(&entry.to_ne_bytes());
            }
            process.set_memory(array_address, &bytes);
        }

        let mut unwinder = RemoteUnwinder::new_for_test(
            process,
            chronon_python_engine::offsets::test_support::free_threaded_debug_offsets(),
        )
        .unwrap();
        unwinder.core.collect_stats = true;
        unwinder
    }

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

    #[test]
    fn thread_local_bytecode_base_is_used() {
        let mut unwinder = free_threaded_unwinder(Some(&[0x5000, 0x6000]));

        assert_eq!(
            calculate_bytecode_offset(
                &mut unwinder,
                CodeObjectAddr::new(0x3000),
                RemoteAddress::new(0x6010),
                TLBCIndex::new(1),
                RemoteAddress::new(0x7000),
            )
            .unwrap(),
            8
        );
        assert_eq!(unwinder.core.stats.tlbc_lookup_failures, 0);
    }

    #[test]
    fn unavailable_thread_local_bytecode_falls_back_to_main() {
        let mut unwinder = free_threaded_unwinder(None);

        assert_eq!(
            calculate_bytecode_offset(
                &mut unwinder,
                CodeObjectAddr::new(0x3000),
                RemoteAddress::new(0x7010),
                TLBCIndex::new(1),
                RemoteAddress::new(0x7000),
            )
            .unwrap(),
            8
        );
        assert_eq!(unwinder.core.stats.tlbc_lookup_failures, 1);
        assert_eq!(
            unwinder
                .core
                .stats
                .error_stats
                .get(SampleErrorKind::CodeObjectTlbcNull),
            1
        );
    }
}

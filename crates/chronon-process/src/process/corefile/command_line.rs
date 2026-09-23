use std::mem::{offset_of, size_of};
use std::path::Path;

use goblin::elf::program_header::{ProgramHeader, PF_W, PT_LOAD};

const ELF_PRARGSZ: usize = 80;
const WORD_SIZE: usize = size_of::<u64>();
const MAX_ARGC: usize = 4096;
const MAX_ARG_STRING_LEN: usize = 128 * 1024;
const MAX_STACK_SCAN_BYTES: usize = 16 * 1024 * 1024;
const MAX_STACK_SEGMENTS: usize = 8;

#[repr(C)]
struct ElfPrpsinfo {
    pr_state: libc::c_char,
    pr_sname: libc::c_char,
    pr_zomb: libc::c_char,
    pr_nice: libc::c_char,
    pr_flag: libc::c_ulong,
    pr_uid: libc::uid_t,
    pr_gid: libc::gid_t,
    pr_pid: libc::pid_t,
    pr_ppid: libc::pid_t,
    pr_pgrp: libc::pid_t,
    pr_sid: libc::pid_t,
    pr_fname: [libc::c_char; 16],
    pr_psargs: [libc::c_char; ELF_PRARGSZ],
}

const PRPSINFO_PR_PSARGS_OFFSET: usize = offset_of!(ElfPrpsinfo, pr_psargs);

pub(super) fn from_core_image(
    segments: &[ProgramHeader],
    core_bytes: &[u8],
    prpsinfo: Option<&[u8]>,
) -> Option<String> {
    let prpsinfo = prpsinfo.and_then(from_prpsinfo);
    // The fixed 80-byte note is also the hint that rejects false stack matches.
    from_initial_stack(segments, core_bytes, prpsinfo.as_deref()).or(prpsinfo)
}

fn from_prpsinfo(data: &[u8]) -> Option<String> {
    let args = data.get(PRPSINFO_PR_PSARGS_OFFSET..PRPSINFO_PR_PSARGS_OFFSET + ELF_PRARGSZ)?;
    let end = args.iter().rposition(|&b| b != 0)? + 1;
    let mut command_line = String::new();
    for arg in args[..end].split(|&b| b == 0).filter(|arg| !arg.is_empty()) {
        push_arg(&mut command_line, arg);
    }
    let command_line = command_line.trim_end().to_string();
    (!command_line.is_empty()).then_some(command_line)
}

fn from_initial_stack(
    segments: &[ProgramHeader],
    core_bytes: &[u8],
    argv0_hint: Option<&str>,
) -> Option<String> {
    let argv0_hint = argv0_hint.map(str::trim).filter(|hint| !hint.is_empty())?;
    let mut stack_segments: Vec<&ProgramHeader> = segments
        .iter()
        .filter(|segment| {
            segment.p_type == PT_LOAD
                && segment.p_flags & PF_W != 0
                && segment.p_filesz >= (WORD_SIZE * 3) as u64
        })
        .collect();
    stack_segments.sort_by_key(|segment| segment.p_vaddr);

    // Search the highest writable segments first, where the initial stack normally lives.
    for segment in stack_segments.iter().rev().take(MAX_STACK_SEGMENTS) {
        let Some(segment_bytes) = segment_file_bytes(core_bytes, segment) else {
            continue;
        };
        if segment_bytes.len() < WORD_SIZE * 3 {
            continue;
        }

        let mut scan_start = segment_bytes.len().saturating_sub(MAX_STACK_SCAN_BYTES);
        scan_start += (WORD_SIZE - scan_start % WORD_SIZE) % WORD_SIZE;
        let scan_end = (segment_bytes.len() - WORD_SIZE * 3) & !(WORD_SIZE - 1);

        // Scan backward on word boundaries and validate the full argc/argv shape.
        for offset in (scan_start..=scan_end).rev().step_by(WORD_SIZE) {
            if let Some(command_line) =
                command_line_at_argv(segments, core_bytes, segment_bytes, offset, argv0_hint)
            {
                return Some(command_line);
            }
        }
    }

    None
}

fn command_line_at_argv(
    segments: &[ProgramHeader],
    core_bytes: &[u8],
    segment_bytes: &[u8],
    offset: usize,
    argv0_hint: &str,
) -> Option<String> {
    let argc = usize::try_from(read_u64_at(segment_bytes, offset)?).ok()?;
    if !(1..=MAX_ARGC).contains(&argc) {
        return None;
    }

    let argv_null_offset = offset.checked_add(WORD_SIZE.checked_mul(argc + 1)?)?;
    if read_u64_at(segment_bytes, argv_null_offset)? != 0 {
        return None;
    }

    let env0_offset = argv_null_offset.checked_add(WORD_SIZE)?;
    let env0_ptr = read_u64_at(segment_bytes, env0_offset)?;
    if env0_ptr != 0 {
        // An environment assignment after argv makes a random word sequence unlikely.
        let env0 = read_c_string_bytes(segments, core_bytes, env0_ptr)?;
        if !is_env_assignment(env0) {
            return None;
        }
    }

    let mut command_line = String::new();
    for index in 0..argc {
        let ptr_offset = offset.checked_add(WORD_SIZE.checked_mul(index + 1)?)?;
        let ptr = read_u64_at(segment_bytes, ptr_offset)?;
        let arg = read_c_string_bytes(segments, core_bytes, ptr)?;
        if !is_plausible_cmdline_part(arg) {
            return None;
        }

        if index == 0 {
            let argv0 = String::from_utf8_lossy(arg);
            if !argv0_matches_hint(&argv0, argv0_hint) {
                return None;
            }
        }
        push_arg(&mut command_line, arg);
    }

    Some(command_line)
}

fn push_arg(command_line: &mut String, arg: &[u8]) {
    if !command_line.is_empty() {
        command_line.push(' ');
    }
    command_line.push_str(&String::from_utf8_lossy(arg));
}

fn argv0_matches_hint(argv0: &str, hint: &str) -> bool {
    argv0 == hint
        || argv0.starts_with(hint)
        || hint.starts_with(argv0)
        || Path::new(argv0)
            .file_name()
            .and_then(|name| name.to_str())
            .zip(Path::new(hint).file_name().and_then(|name| name.to_str()))
            .is_some_and(|(argv0_name, hint_name)| argv0_name == hint_name)
}

fn read_c_string_bytes<'a>(
    segments: &[ProgramHeader],
    core_bytes: &'a [u8],
    addr: u64,
) -> Option<&'a [u8]> {
    let segment = find_segment(segments, addr)?;
    let offset_in_segment = addr.checked_sub(segment.p_vaddr)?;
    if offset_in_segment >= segment.p_filesz {
        return None;
    }

    let file_offset = segment.p_offset.checked_add(offset_in_segment)?;
    let start = usize::try_from(file_offset).ok()?;
    let available = usize::try_from(segment.p_filesz - offset_in_segment).ok()?;
    let len = available.min(MAX_ARG_STRING_LEN);
    let end = start.checked_add(len)?;
    let bytes = core_bytes.get(start..end)?;
    let nul = bytes.iter().position(|&b| b == 0)?;
    Some(&bytes[..nul])
}

fn find_segment(segments: &[ProgramHeader], addr: u64) -> Option<&ProgramHeader> {
    let idx = segments
        .binary_search_by(|segment| segment.p_vaddr.cmp(&addr))
        .unwrap_or_else(|insert_pos| insert_pos.saturating_sub(1));
    segments.get(idx).filter(|segment| {
        addr >= segment.p_vaddr && addr < segment.p_vaddr.saturating_add(segment.p_memsz)
    })
}

fn segment_file_bytes<'a>(core_bytes: &'a [u8], segment: &ProgramHeader) -> Option<&'a [u8]> {
    let start = usize::try_from(segment.p_offset).ok()?;
    let len = usize::try_from(segment.p_filesz).ok()?;
    let end = start.checked_add(len)?;
    core_bytes.get(start..end)
}

fn read_u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    bytes
        .get(offset..offset.checked_add(WORD_SIZE)?)?
        .try_into()
        .ok()
        .map(u64::from_ne_bytes)
}

fn is_env_assignment(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .position(|&b| b == b'=')
        .is_some_and(|pos| pos > 0)
}

fn is_plausible_cmdline_part(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes
            .iter()
            .all(|&b| matches!(b, b'\t' | b'\n' | b'\r' | 0x20..=0x7e | 0x80..=0xff))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prpsinfo_reads_fixed_args_field() {
        let mut data = vec![0; PRPSINFO_PR_PSARGS_OFFSET + ELF_PRARGSZ];
        let args = b"python script.py --flag";
        data[PRPSINFO_PR_PSARGS_OFFSET..PRPSINFO_PR_PSARGS_OFFSET + args.len()]
            .copy_from_slice(args);

        assert_eq!(
            from_prpsinfo(&data),
            Some("python script.py --flag".to_string())
        );
    }

    #[test]
    fn prpsinfo_trims_trailing_padding() {
        let mut data = vec![0; PRPSINFO_PR_PSARGS_OFFSET + ELF_PRARGSZ];
        let args = b"python script.py   ";
        data[PRPSINFO_PR_PSARGS_OFFSET..PRPSINFO_PR_PSARGS_OFFSET + args.len()]
            .copy_from_slice(args);

        assert_eq!(from_prpsinfo(&data), Some("python script.py".to_string()));
    }

    #[test]
    fn prpsinfo_joins_nul_separated_args() {
        let mut data = vec![0; PRPSINFO_PR_PSARGS_OFFSET + ELF_PRARGSZ];
        let args = b"python\0script.py\0--flag";
        data[PRPSINFO_PR_PSARGS_OFFSET..PRPSINFO_PR_PSARGS_OFFSET + args.len()]
            .copy_from_slice(args);

        assert_eq!(
            from_prpsinfo(&data),
            Some("python script.py --flag".to_string())
        );
    }

    #[test]
    fn prpsinfo_omits_missing_args() {
        let data = vec![0; PRPSINFO_PR_PSARGS_OFFSET + ELF_PRARGSZ];
        assert_eq!(from_prpsinfo(&data), None);
        assert_eq!(from_prpsinfo(&[]), None);
    }

    #[test]
    fn initial_stack_reads_full_argv() {
        const STACK_ADDR: u64 = 0x7fff_0000;
        let mut core = vec![0; 512];
        let segment = ProgramHeader {
            p_type: PT_LOAD,
            p_flags: PF_W,
            p_offset: 0,
            p_vaddr: STACK_ADDR,
            p_paddr: 0,
            p_filesz: core.len() as u64,
            p_memsz: core.len() as u64,
            p_align: 4096,
        };

        write_word(&mut core, 0x40, 3);
        write_word(&mut core, 0x48, STACK_ADDR + 0x100);
        write_word(&mut core, 0x50, STACK_ADDR + 0x120);
        write_word(&mut core, 0x58, STACK_ADDR + 0x140);
        write_word(&mut core, 0x60, 0);
        write_word(&mut core, 0x68, STACK_ADDR + 0x160);

        write_cstr(&mut core, 0x100, b"../../python/main/python");
        write_cstr(&mut core, 0x120, b"-m");
        write_cstr(&mut core, 0x140, b"test");
        write_cstr(&mut core, 0x160, b"SHELL=/usr/bin/zsh");

        assert_eq!(
            from_initial_stack(&[segment], &core, Some("../../python/main/python")),
            Some("../../python/main/python -m test".to_string())
        );
    }

    #[test]
    fn initial_stack_recovers_single_long_argv0() {
        const STACK_ADDR: u64 = 0x7fff_0000;
        let argv0 = format!("bin/{}", "long-python-executable-name-".repeat(4));
        let mut core = vec![0; 512];
        let segment = ProgramHeader {
            p_type: PT_LOAD,
            p_flags: PF_W,
            p_offset: 0,
            p_vaddr: STACK_ADDR,
            p_paddr: 0,
            p_filesz: core.len() as u64,
            p_memsz: core.len() as u64,
            p_align: 4096,
        };
        let mut prpsinfo = vec![0; PRPSINFO_PR_PSARGS_OFFSET + ELF_PRARGSZ];
        prpsinfo[PRPSINFO_PR_PSARGS_OFFSET..PRPSINFO_PR_PSARGS_OFFSET + ELF_PRARGSZ]
            .copy_from_slice(&argv0.as_bytes()[..ELF_PRARGSZ]);

        write_word(&mut core, 0x40, 1);
        write_word(&mut core, 0x48, STACK_ADDR + 0x100);
        write_word(&mut core, 0x50, 0);
        write_word(&mut core, 0x58, STACK_ADDR + 0x180);

        write_cstr(&mut core, 0x100, argv0.as_bytes());
        write_cstr(&mut core, 0x180, b"SHELL=/usr/bin/zsh");

        assert_eq!(
            from_core_image(&[segment], &core, Some(&prpsinfo)),
            Some(argv0)
        );
    }

    fn write_word(bytes: &mut [u8], offset: usize, value: u64) {
        bytes[offset..offset + size_of::<u64>()].copy_from_slice(&value.to_ne_bytes());
    }

    fn write_cstr(bytes: &mut [u8], offset: usize, value: &[u8]) {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    }
}

//! Linux process-state inspection via `/proc`.
//!
//! This initial implementation detects process liveness and thread run state,
//! and uses the executable path alone to spot cross-binary exec transitions.

use std::io::Read;

use crate::{NativeThreadId, ProcessImageIdentity};

use super::CpuState;

pub(super) fn process_exists(pid: i32) -> bool {
    let mut tasks = match std::fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(tasks) => tasks,
        Err(err) => return !matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
    };

    let mut saw_leader = false;
    for entry in &mut tasks {
        let Ok(entry) = entry else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Ok(tid) = file_name.parse::<i32>() else {
            continue;
        };
        if tid != pid {
            return true;
        }
        saw_leader = true;
    }

    if !saw_leader {
        return false;
    }

    let stat = match std::fs::read(format!("/proc/{pid}/task/{pid}/stat")) {
        Ok(stat) => stat,
        Err(err) => return !matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)),
    };

    let Some(close_paren) = stat.iter().rposition(|&byte| byte == b')') else {
        return true;
    };
    let Some(&state) = stat.get(close_paren + 2) else {
        return true;
    };

    !matches!(state, b'Z' | b'X' | b'x')
}

pub(super) fn process_image_identity(pid: i32) -> Option<ProcessImageIdentity> {
    let mut executable_path = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()?
        .to_string_lossy()
        .into_owned();
    if let Some(stripped) = executable_path.strip_suffix(" (deleted)") {
        executable_path = stripped.to_owned();
    }
    Some(ProcessImageIdentity::new(executable_path, None))
}

pub(super) fn thread_cpu_state(pid: i32, tid: NativeThreadId) -> CpuState {
    let stat_path = format!("/proc/{pid}/task/{}/stat", tid.as_u64());
    let Ok(mut file) = std::fs::File::open(&stat_path) else {
        return CpuState::Unknown;
    };

    let mut buffer = [0u8; 2048];
    let Ok(bytes_read) = file.read(&mut buffer[..2047]) else {
        return CpuState::Unknown;
    };
    if bytes_read == 0 {
        return CpuState::Unknown;
    }

    parse_thread_cpu_state(&buffer[..bytes_read])
}

fn parse_thread_cpu_state(bytes: &[u8]) -> CpuState {
    let Some(close_paren) = bytes.iter().rposition(|&byte| byte == b')') else {
        return CpuState::Unknown;
    };

    let mut state_index = close_paren + 2;
    if state_index < bytes.len() && bytes[state_index] == b' ' {
        state_index += 1;
    }

    let Some(&state) = bytes.get(state_index) else {
        return CpuState::Unknown;
    };

    match state {
        b'R' => CpuState::Running,
        b'S' | b'D' | b'T' | b't' | b'Z' | b'I' | b'X' => CpuState::Idle,
        _ => CpuState::Unknown,
    }
}

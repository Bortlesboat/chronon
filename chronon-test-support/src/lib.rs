#![cfg(any(target_os = "linux", target_os = "macos"))]

//! Shared helpers for Chronon workspace tests.

use bytemuck::Pod;
use chronon_process::{Error, Pid, ProcessMemory, RemoteAddress, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use perfetto_protos::trace::Trace;
use perfetto_protos::trace_packet::trace_packet;
use perfetto_protos::track_event::track_event::Type;
use protobuf::Message;

/// Read and parse a JSON test artifact with a useful failure preview.
pub fn read_json_file(path: &str) -> std::io::Result<serde_json::Value> {
    let content = std::fs::read_to_string(path)?;
    serde_json::from_str(&content).map_err(|error| {
        let preview: String = content.chars().take(500).collect();
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Failed to parse {path}: {error}\nContent preview: {preview}"),
        )
    })
}

/// Decode a Chrometrace protobuf test artifact.
pub fn read_chrometrace_trace(path: impl AsRef<Path>) -> std::io::Result<Trace> {
    let path = path.as_ref();
    let mut file = std::fs::File::open(path)?;
    Trace::parse_from_reader(&mut file).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("decode {} as Chrometrace protobuf: {error}", path.display()),
        )
    })
}

/// Check that a Chrometrace artifact contains at least one slice.
pub fn assert_chrometrace_trace(path: impl AsRef<Path>) -> std::io::Result<()> {
    let path = path.as_ref();
    let trace = read_chrometrace_trace(path)?;
    if trace.packet.iter().any(|packet| {
        matches!(
            &packet.data,
            Some(trace_packet::Data::TrackEvent(event))
                if event.type_() == Type::TYPE_SLICE_BEGIN
        )
    }) {
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "{} contains no slice-begin TrackEvent packets",
            path.display()
        ),
    ))
}

/// Remove CSI-style escape sequences that end in an ASCII letter.
///
/// Other ANSI control sequences are left unchanged.
#[must_use]
pub fn strip_ansi(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for code_ch in chars.by_ref() {
                if code_ch.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

#[derive(Clone, Default)]
/// In-memory [`ProcessMemory`] implementation for unit tests.
///
/// Reads may start at an inserted address or at an offset within one inserted
/// region. Writes update a containing region when possible and create a new
/// region otherwise. Inserted regions must not overlap. If they do, containing
/// region lookup depends on hash-map iteration order.
pub struct MockProcess {
    memory: RefCell<HashMap<usize, Vec<u8>>>,
    pid: i32,
}

impl MockProcess {
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            memory: RefCell::new(HashMap::new()),
            pid,
        }
    }

    pub fn set_memory(&self, addr: usize, data: &[u8]) {
        self.memory.borrow_mut().insert(addr, data.to_vec());
    }

    pub fn set_value<T: Copy + Pod>(&self, addr: usize, value: T) {
        self.set_memory(addr, bytemuck::bytes_of(&value));
    }
}

impl ProcessMemory for MockProcess {
    fn read(&self, addr: RemoteAddress, buf: &mut [u8]) -> Result<()> {
        let addr = addr.as_usize();
        let memory = self.memory.borrow();

        if let Some(data) = memory.get(&addr).filter(|data| data.len() >= buf.len()) {
            buf.copy_from_slice(&data[..buf.len()]);
            return Ok(());
        }

        for (&base, data) in memory.iter() {
            if addr >= base && addr < base + data.len() {
                let offset = addr - base;
                if data.len() - offset >= buf.len() {
                    buf.copy_from_slice(&data[offset..offset + buf.len()]);
                    return Ok(());
                }
            }
        }

        Err(Error::MemoryRead {
            address: addr,
            size: buf.len(),
            source: std::io::Error::from_raw_os_error(libc::EFAULT),
        })
    }

    fn write(&self, addr: RemoteAddress, data: &[u8]) -> Result<()> {
        let addr = addr.as_usize();
        let mut memory = self.memory.borrow_mut();

        for (&base, existing) in memory.iter_mut() {
            if addr >= base && addr < base + existing.len() {
                let offset = addr - base;
                if existing.len() - offset >= data.len() {
                    existing[offset..offset + data.len()].copy_from_slice(data);
                    return Ok(());
                }
            }
        }

        memory.insert(addr, data.to_vec());
        Ok(())
    }

    fn pid(&self) -> Pid {
        Pid::from_raw(self.pid)
    }

    #[cfg(target_os = "macos")]
    fn task(&self) -> mach2::mach_types::task_t {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values_and_subranges() {
        let mock = MockProcess::new(1234);
        mock.set_value(0x1000, 0x1234_5678_9abc_def0_u64);
        assert_eq!(
            mock.read_value::<u64>(RemoteAddress::new(0x1000)).unwrap(),
            0x1234_5678_9abc_def0
        );

        let mut bytes = [0; 2];
        mock.read(RemoteAddress::new(0x1002), &mut bytes).unwrap();
        assert_eq!(bytes, 0x1234_5678_9abc_def0_u64.to_ne_bytes()[2..4]);
    }

    #[test]
    fn rejects_unmapped_reads() {
        let mut bytes = [0; 4];
        assert!(MockProcess::default()
            .read(RemoteAddress::new(0x9999), &mut bytes)
            .is_err());
    }
}

//! Reader for OpenTelemetry process and thread context sharing.
//!
//! An instrumented process publishes an `OTEL_CTX` mapping (OTEP 4719) whose
//! payload names the thread context schema. Each of its threads then points
//! the exported TLS variable `otel_thread_ctx_v1` at a record that holds the
//! thread's active span (OTEP 4947).
//!
//! Discovery is retried until it succeeds, because the writer is usually loaded
//! after profiling starts. After that, each thread read costs a few remote
//! reads. Thread pointers and the DTV follow the x86-64 glibc layout.

mod protocol;
mod tls;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use bytemuck::Pod;
use goblin::elf::Elf;
use memmap2::Mmap;

use crate::elf::{
    collect_load_segments, compute_vma_bias_for_mapping_strict_pagesz, system_page_size,
};
use crate::proc_maps::{open_mapped_file, proc_maps_entries_iter, ProcMapEntry};
use crate::{ProcessMemory, RemoteAddress, TraceContext};

use protocol::{read_record, ProcessContext};
use tls::{TlsAccess, TlsLocation};

/// Mapping names a publisher can leave, depending on which of memfd and
/// `PR_SET_VMA_ANON_NAME` succeeded.
const PROCESS_CONTEXT_NAMES: [&str; 3] = [
    "[anon_shmem:OTEL_CTX]",
    "[anon:OTEL_CTX]",
    "/memfd:OTEL_CTX",
];
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Reads the span each thread of one process publishes.
#[derive(Default)]
pub struct ThreadContextReader {
    discovery: Discovery,
    /// Images, by device and inode, that do not define the variable.
    images_without_variable: HashSet<(u64, u64)>,
}

#[derive(Default)]
enum Discovery {
    #[default]
    Unsearched,
    Pending {
        retry_at: Instant,
    },
    Resolved(TlsLocation),
}

impl ThreadContextReader {
    /// Look for the thread context variable until it is found.
    ///
    /// Discovery parses the target's images, so call this while no target
    /// thread is stopped.
    pub fn refresh<P: ProcessMemory>(&mut self, memory: &P) {
        let now = Instant::now();
        match self.discovery {
            Discovery::Resolved(_) => return,
            Discovery::Pending { retry_at } if now < retry_at => return,
            Discovery::Pending { .. } | Discovery::Unsearched => {}
        }
        self.discovery = Discovery::Pending {
            retry_at: now + RETRY_INTERVAL,
        };
        if let Some(location) = self.resolve(memory) {
            self.discovery = Discovery::Resolved(location);
            tracing::debug!(
                target: "chronon::otel_context",
                ?location,
                "resolved OpenTelemetry thread context"
            );
        }
    }

    /// Read the active span of the thread whose thread pointer is `thread_pointer`.
    pub fn read<P: ProcessMemory>(&self, memory: &P, thread_pointer: u64) -> Option<TraceContext> {
        let Discovery::Resolved(location) = self.discovery else {
            return None;
        };
        let variable = location.variable_address(memory, thread_pointer)?;
        read_record(memory, variable)
    }

    fn resolve<P: ProcessMemory>(&mut self, memory: &P) -> Option<TlsLocation> {
        let maps = std::fs::read_to_string(format!("/proc/{}/maps", memory.pid())).ok()?;
        let entries: Vec<ProcMapEntry> = proc_maps_entries_iter(&maps)
            .filter_map(Result::ok)
            .collect();
        // musl's DTV has a different layout.
        if entries
            .iter()
            .any(|entry| entry.name().contains("/ld-musl-"))
        {
            return None;
        }
        let has_schema = entries
            .iter()
            .filter(|entry| PROCESS_CONTEXT_NAMES.contains(&entry.name()))
            .filter_map(|entry| ProcessContext::read(memory, entry.address_range.start as u64))
            .any(|context| context.has_thread_context_schema());
        // Without the schema, the TLS variable's layout is unknown.
        if !has_schema {
            return None;
        }
        self.find_variable(memory, &entries)
    }

    fn find_variable<P: ProcessMemory>(
        &mut self,
        memory: &P,
        entries: &[ProcMapEntry],
    ) -> Option<TlsLocation> {
        for entry in entries {
            let identity = (entry.device, entry.inode);
            if entry.file_offset != 0
                || entry.inode == 0
                || self.images_without_variable.contains(&identity)
            {
                continue;
            }
            let Some(path) = entry.path() else {
                continue;
            };
            let range = entry.address_range.start as u64..entry.address_range.end as u64;
            let Ok(file) = open_mapped_file(memory.pid().as_raw(), path, range.clone(), identity)
            else {
                continue;
            };
            // SAFETY: loaded images are immutable while their read-only mapping is used.
            let Ok(image) = (unsafe { Mmap::map(&file) }) else {
                continue;
            };
            let Some((access, elf)) = Elf::parse(&image)
                .ok()
                .and_then(|elf| Some((TlsAccess::find(&elf)?, elf)))
            else {
                self.images_without_variable.insert(identity);
                continue;
            };
            let segments = collect_load_segments(&elf);
            let Some(bias) = compute_vma_bias_for_mapping_strict_pagesz(
                &segments,
                entry.file_offset,
                range.start,
                range.end - range.start,
                system_page_size(),
            ) else {
                continue;
            };
            let end = segments
                .iter()
                .map(|segment| segment.p_vaddr + segment.p_memsz)
                .max()
                .unwrap_or(0);
            // The loader may not have relocated the slot yet; try again later.
            return access.locate(memory, bias, bias..bias.wrapping_add(end));
        }
        None
    }
}

fn read<T: Pod>(memory: &impl ProcessMemory, address: u64) -> Option<T> {
    memory.read_value(RemoteAddress::new(address as usize)).ok()
}

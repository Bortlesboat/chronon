//! Reader for OpenTelemetry process and thread context sharing.
//!
//! An instrumented process publishes an `OTEL_CTX` mapping (OTEP 4719) whose
//! payload names the thread context schema. Each of its threads then points
//! the exported TLS variable `otel_thread_ctx_v1` at a record that holds the
//! thread's active span (OTEP 4947).
//!
//! Discovery is retried until it succeeds, because the writer is usually loaded
//! after profiling starts. After that, each thread read costs a few remote
//! reads. The target libc ABI determines the layout of thread-local storage.

mod layout;
mod protocol;
mod tls;

use std::collections::HashSet;
use std::io::Read;
use std::time::{Duration, Instant};

use bytemuck::Pod;
use goblin::elf::Elf;
use memmap2::Mmap;

use crate::elf::{
    collect_load_segments, compute_vma_bias_for_mapping_strict_pagesz, system_page_size,
};
use crate::proc_maps::{open_mapped_file, proc_maps_entries_iter, ProcMapEntry};
use crate::{ProcessMemory, RemoteAddress, TraceContext};

use layout::{Architecture, ThreadLayout};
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
    Resolved(ThreadVariable),
}

#[derive(Clone, Copy, Debug)]
struct ThreadVariable {
    location: TlsLocation,
    layout: ThreadLayout,
}

impl ThreadContextReader {
    /// Look for the thread context variable until it is found.
    ///
    /// Discovery parses the target's images, so call this while no target
    /// thread is stopped.
    pub fn refresh<P: ProcessMemory>(&mut self, memory: &P) {
        if matches!(self.discovery, Discovery::Resolved(_)) {
            return;
        }
        let now = Instant::now();
        if matches!(self.discovery, Discovery::Pending { retry_at } if now < retry_at) {
            return;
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
        let Discovery::Resolved(variable) = self.discovery else {
            return None;
        };
        let address =
            variable
                .location
                .variable_address(memory, thread_pointer, variable.layout)?;
        read_record(memory, address)
    }

    /// Read the span for a target pthread handle, as stored in CPython's thread_id.
    /// Returns None until both the TLS location and the target pthread layout are known.
    pub fn read_pthread<P: ProcessMemory>(&self, memory: &P, pthread: u64) -> Option<TraceContext> {
        let Discovery::Resolved(variable) = self.discovery else {
            return None;
        };
        self.read(memory, pthread.checked_add(variable.layout.pthread_to_tp)?)
    }

    fn resolve<P: ProcessMemory>(&mut self, memory: &P) -> Option<ThreadVariable> {
        let mut file = std::fs::File::open(format!("/proc/{}/maps", memory.pid())).ok()?;
        // procfs reports a file size of zero. Start with a page for the mappings.
        let mut maps = String::with_capacity(system_page_size() as usize);
        file.read_to_string(&mut maps).ok()?;
        // Most processes have no publisher. Skip parsing every mapping on each retry.
        if !maps.contains("OTEL_CTX") {
            return None;
        }
        let entries: Vec<ProcMapEntry> = proc_maps_entries_iter(&maps)
            .filter_map(Result::ok)
            .collect();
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
    ) -> Option<ThreadVariable> {
        for entry in entries {
            let identity = (entry.device, entry.inode);
            if self.images_without_variable.contains(&identity) {
                continue;
            }
            let Some(image) = mapped_image(memory, entry) else {
                continue;
            };
            let Some((elf, arch, access)) = Elf::parse(&image).ok().and_then(|elf| {
                let arch = Architecture::from_elf(&elf)?;
                let access = TlsAccess::find(&elf, arch)?;
                Some((elf, arch, access))
            }) else {
                self.images_without_variable.insert(identity);
                continue;
            };
            let range = entry.address_range.start as u64..entry.address_range.end as u64;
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
            let end = segments.iter().try_fold(0, |end, segment| {
                Some(end.max(segment.p_vaddr.checked_add(segment.p_memsz)?))
            })?;
            let layout = ThreadLayout::detect(memory, entries, arch, access)?;
            // The loader may not have relocated the slot yet; try again later.
            let location = access.locate(memory, bias, bias..bias.checked_add(end)?, layout)?;
            return Some(ThreadVariable { location, layout });
        }
        None
    }
}

fn mapped_image(memory: &impl ProcessMemory, entry: &ProcMapEntry) -> Option<Mmap> {
    if entry.file_offset != 0 || entry.inode == 0 {
        return None;
    }
    let range = entry.address_range.start as u64..entry.address_range.end as u64;
    let file = open_mapped_file(
        memory.pid().as_raw(),
        entry.path()?,
        range,
        (entry.device, entry.inode),
    )
    .ok()?;
    // SAFETY: loaded images are immutable while their read-only mapping is used.
    unsafe { Mmap::map(&file) }.ok()
}

fn read<T: Pod>(memory: &impl ProcessMemory, address: u64) -> Option<T> {
    memory.read_value(RemoteAddress::new(address as usize)).ok()
}

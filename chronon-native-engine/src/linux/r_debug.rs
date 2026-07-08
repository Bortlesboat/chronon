//! `r_debug` structure reading from live processes.
//!
//! Finds the `r_debug` rendezvous structure via:
//! 1. Find main executable base address from `/proc/<pid>/maps`
//! 2. Parse its ELF headers to find `PT_DYNAMIC` segment
//! 3. Scan dynamic section for `DT_DEBUG` entry
//! 4. Read `r_debug` at that address
//!
//! This module is only available on Linux.

use chronon_process::proc_maps::proc_maps_entries;
use chronon_process::{Error, ProcessMemory, RemoteAddress, Result};
use goblin::container::Ctx;
use goblin::elf::dynamic::{Dyn, DT_DEBUG, DT_NULL};
use goblin::elf::header::ET_DYN;
use goblin::elf::program_header::{ProgramHeader, PT_DYNAMIC};
use goblin::elf::Elf;
use rustc_hash::FxHashSet;
use scroll::Pread;

/// Linker state from `r_debug.r_state`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum LinkerState {
    /// `RT_CONSISTENT` - safe to read `link_map`
    Consistent = 0,
    /// `RT_ADD` - library being added (dlopen in progress)
    Add = 1,
    /// `RT_DELETE` - library being removed (dlclose in progress)
    Delete = 2,
}

impl From<i32> for LinkerState {
    fn from(value: i32) -> Self {
        match value {
            1 => LinkerState::Add,
            2 => LinkerState::Delete,
            _ => LinkerState::Consistent,
        }
    }
}

/// struct `r_debug` - the legacy rendezvous structure used by the run-time
/// dynamic linker to communicate details of shared object loading to the debugger.
/// Source: glibc elf/link.h
#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct RDebug {
    pub r_version: i32, // Version number for this protocol (should be > 0)
    _pad: i32,          // Padding for 64-bit alignment
    pub r_map: u64,     // Head of the chain of loaded objects (struct link_map *)
    pub r_brk: u64,     // Address of function called when linker maps/unmaps libraries
    pub r_state: i32,   // RT_CONSISTENT=0, RT_ADD=1, RT_DELETE=2
    _pad2: i32,         // Padding for 64-bit alignment
    pub r_ldbase: u64,  // Base address the linker is loaded at
}

#[cfg(target_pointer_width = "32")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct RDebug {
    pub r_version: i32, // Version number for this protocol (should be > 0)
    pub r_map: u32,     // Head of the chain of loaded objects (struct link_map *)
    pub r_brk: u32,     // Address of function called when linker maps/unmaps libraries
    pub r_state: i32,   // RT_CONSISTENT=0, RT_ADD=1, RT_DELETE=2
    pub r_ldbase: u32,  // Base address the linker is loaded at
}

/// struct `link_map` - structure describing a loaded shared object.
/// Source: glibc elf/link.h
#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct LinkMap {
    pub l_addr: u64, // Difference between address in ELF file and addresses in memory
    pub l_name: u64, // Absolute file name object was found in (char *)
    pub l_ld: u64,   // Dynamic section of the shared object (ElfW(Dyn) *)
    pub l_next: u64, // Chain of loaded objects (struct link_map *)
    pub l_prev: u64, // Chain of loaded objects (struct link_map *)
}

#[cfg(target_pointer_width = "32")]
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct LinkMap {
    pub l_addr: u32, // Difference between address in ELF file and addresses in memory
    pub l_name: u32, // Absolute file name object was found in (char *)
    pub l_ld: u32,   // Dynamic section of the shared object (ElfW(Dyn) *)
    pub l_next: u32, // Chain of loaded objects (struct link_map *)
    pub l_prev: u32, // Chain of loaded objects (struct link_map *)
}

fn invalid_elf(error: goblin::error::Error) -> Error {
    Error::BinaryParse {
        format: chronon_process::BinaryFormat::Elf,
        path: None,
        source: error,
    }
}

/// Reader for `r_debug` from a live process.
///
/// This reader finds the `r_debug` structure by:
/// 1. Reading `/proc/<pid>/maps` to find the main executable base
/// 2. Reading the ELF header and program headers from process memory
/// 3. Finding the `PT_DYNAMIC` segment
/// 4. Scanning the dynamic section for `DT_DEBUG`
/// 5. Reading `r_debug` from that address
pub struct RDebugReader<P> {
    pid: i32,
    process: P,
    rendezvous_addr: u64,
}

impl<P: ProcessMemory> RDebugReader<P> {
    fn remote_address(addr: u64) -> Result<RemoteAddress> {
        let addr = usize::try_from(addr).map_err(|_| {
            Error::InvalidData(format!(
                "Address out of range for current target: 0x{addr:x}"
            ))
        })?;
        Ok(RemoteAddress::new(addr))
    }

    fn add_address(base: u64, offset: u64) -> Result<u64> {
        base.checked_add(offset).ok_or_else(|| {
            Error::InvalidData(format!(
                "Remote address overflow: 0x{base:x} + 0x{offset:x}"
            ))
        })
    }

    fn read_struct<T: bytemuck::Pod>(&self, addr: u64) -> Result<T> {
        self.process.read_value(Self::remote_address(addr)?)
    }

    fn read_link_map(&self, addr: u64) -> Result<LinkMap> {
        self.read_struct(addr)
    }

    /// Create a new reader, finding `r_debug` via `DT_DEBUG`.
    ///
    /// # Errors
    /// Returns an error when the linker rendezvous cannot be located or read.
    pub fn new(pid: i32, process: P) -> Result<Self> {
        let mut reader = Self {
            pid,
            process,
            rendezvous_addr: 0,
        };

        reader.find_rendezvous()?;
        if reader.rendezvous_addr == 0 {
            return Err(Error::InvalidData("r_debug address is null".to_string()));
        }
        Ok(reader)
    }

    /// Get the `r_brk` callback address from the linker rendezvous structure.
    ///
    /// # Errors
    /// Returns an error if reading the `r_debug` structure fails.
    pub fn r_brk_address(&self) -> Result<u64> {
        let r_debug = self.read_r_debug()?;
        #[cfg(target_pointer_width = "64")]
        {
            Ok(r_debug.r_brk)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Ok(r_debug.r_brk as u64)
        }
    }

    /// Read current linker state.
    ///
    /// # Errors
    /// Returns an error if reading the `r_debug` structure fails.
    pub fn linker_state(&self) -> Result<LinkerState> {
        let r_debug = self.read_r_debug()?;
        Ok(LinkerState::from(r_debug.r_state))
    }

    /// Get the `r_map` pointer (head of `link_map` chain).
    ///
    /// This can be used for change detection: if the pointer changes,
    /// libraries may have been loaded or unloaded.
    ///
    /// # Errors
    /// Returns an error if reading the `r_debug` structure fails.
    pub fn link_map_head(&self) -> Result<u64> {
        let r_debug = self.read_r_debug()?;
        #[cfg(target_pointer_width = "64")]
        {
            Ok(r_debug.r_map)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Ok(r_debug.r_map as u64)
        }
    }

    /// Check if the linker is in a consistent state (safe to enumerate libraries).
    ///
    /// Returns whether the linker state is `RT_CONSISTENT`.
    ///
    /// # Errors
    /// Returns an error when the linker state cannot be read.
    pub fn is_consistent(&self) -> Result<bool> {
        self.linker_state()
            .map(|state| state == LinkerState::Consistent)
    }

    /// Read the full `r_debug` structure.
    ///
    /// # Errors
    /// Returns an error if the rendezvous address was not found or reading memory fails.
    pub fn read_r_debug(&self) -> Result<RDebug> {
        if self.rendezvous_addr == 0 {
            return Err(Error::InvalidData("r_debug address not found".to_string()));
        }

        self.read_struct(self.rendezvous_addr)
    }

    /// Get the rendezvous address (for debugging).
    pub fn rendezvous_addr(&self) -> u64 {
        self.rendezvous_addr
    }

    /// Read the `l_next` pointer from a `link_map` entry at `addr`.
    pub fn read_link_map_next(&self, addr: u64) -> Result<u64> {
        let link_map = self.read_link_map(addr)?;
        #[cfg(target_pointer_width = "64")]
        {
            Ok(link_map.l_next)
        }
        #[cfg(target_pointer_width = "32")]
        {
            Ok(link_map.l_next as u64)
        }
    }

    /// Walk the `link_map` chain and return the address of the tail entry
    /// (the one whose `l_next` is NULL).
    pub fn link_map_tail(&self) -> Result<u64> {
        let r_map = self.link_map_head()?;

        if r_map == 0 {
            return Err(Error::InvalidData("r_map is NULL".to_string()));
        }

        let mut current = r_map;
        let max_entries = 1000;
        let mut visited = FxHashSet::default();

        for _ in 0..max_entries {
            if !visited.insert(current) {
                return Err(Error::InvalidData("link_map cycle detected".into()));
            }
            let next = self.read_link_map_next(current)?;
            if next == 0 {
                return Ok(current);
            }
            current = next;
        }

        Ok(current)
    }

    /// Enumerate all loaded libraries from the `link_map` chain.
    ///
    /// Returns a vector of (`base_address`, path) for each loaded library.
    /// The first entry is typically the main executable (with empty path).
    /// # Errors
    /// Returns an error if reading the `r_debug` or `link_map` structures fails.
    pub fn enumerate_libraries(&self) -> Result<Vec<(u64, String)>> {
        let r_map = self.link_map_head()?;

        if r_map == 0 {
            return Ok(Vec::new());
        }

        let mut libraries = Vec::new();
        let mut current = r_map;
        let max_entries = 1000; // Safety limit
        let mut visited = FxHashSet::default();

        for _ in 0..max_entries {
            if current == 0 {
                return Ok(libraries);
            }
            if !visited.insert(current) {
                return Err(Error::InvalidData("link_map cycle detected".into()));
            }

            let link_map = self.read_link_map(current)?;

            #[cfg(target_pointer_width = "64")]
            let (l_addr, l_name, l_next) = (link_map.l_addr, link_map.l_name, link_map.l_next);
            #[cfg(target_pointer_width = "32")]
            let (l_addr, l_name, l_next) = (
                link_map.l_addr as u64,
                link_map.l_name as u64,
                link_map.l_next as u64,
            );

            let path = if l_name != 0 {
                self.read_c_string(l_name)?
            } else {
                String::new()
            };

            libraries.push((l_addr, path));
            current = l_next;
        }

        Ok(libraries)
    }

    /// Read a null-terminated C string from process memory.
    fn read_c_string(&self, addr: u64) -> Result<String> {
        let mut bytes = Vec::with_capacity(256);
        let mut offset = 0u64;
        let max_len = 4096; // Safety limit

        loop {
            if offset >= max_len {
                break;
            }

            let mut byte = [0u8; 1];
            self.process.read(
                Self::remote_address(Self::add_address(addr, offset)?)?,
                &mut byte,
            )?;

            if byte[0] == 0 {
                break;
            }
            bytes.push(byte[0]);
            offset += 1;
        }

        Ok(String::from_utf8_lossy(&bytes).to_string())
    }

    /// Find the `r_debug` address via `DT_DEBUG`.
    fn find_rendezvous(&mut self) -> Result<()> {
        // Step 1: Find the main executable base address
        let main_base = self.find_main_executable_base()?;
        tracing::debug!(
            target: "chronon::unwinder::native",
            "Found main executable at base 0x{:x}",
            main_base
        );

        // Step 2: Read ELF header to validate and get program header info
        let mut ehdr_buf = [0u8; 64]; // ELF64 header is 64 bytes
        self.process
            .read(Self::remote_address(main_base)?, &mut ehdr_buf)?;

        let header = Elf::parse_header(&ehdr_buf).map_err(invalid_elf)?;
        let ctx = Ctx::new(
            header.container().map_err(invalid_elf)?,
            header.endianness().map_err(invalid_elf)?,
        );
        #[cfg(target_pointer_width = "64")]
        if !ctx.is_big() {
            return Err(Error::InvalidData(
                "Cannot read a 32-bit linker rendezvous from a 64-bit build".to_string(),
            ));
        }
        #[cfg(target_pointer_width = "32")]
        if ctx.is_big() {
            return Err(Error::InvalidData(
                "Cannot read a 64-bit linker rendezvous from a 32-bit build".to_string(),
            ));
        }

        let e_type = header.e_type;
        let is_pie = e_type == ET_DYN;
        let e_phoff = header.e_phoff;
        let e_phentsize = usize::from(header.e_phentsize);
        let e_phnum = usize::from(header.e_phnum);
        let phdr_size = ProgramHeader::size(ctx);
        if e_phentsize < phdr_size {
            return Err(Error::InvalidData(format!(
                "ELF program header size {e_phentsize} is smaller than expected {phdr_size}"
            )));
        }

        tracing::debug!(
            target: "chronon::unwinder::native",
            "ELF type: {} (PIE={})",
            e_type,
            is_pie
        );

        // Step 3: Find PT_DYNAMIC segment
        let mut dynamic_addr: Option<u64> = None;
        let mut phdr_buf = [0u8; goblin::elf64::program_header::SIZEOF_PHDR];
        let entry_size = u64::try_from(e_phentsize)
            .map_err(|_| Error::InvalidData("Program header size overflow".into()))?;

        for i in 0..e_phnum {
            let index = u64::try_from(i)
                .map_err(|_| Error::InvalidData("Program header index overflow".into()))?;
            let entry_offset = index
                .checked_mul(entry_size)
                .ok_or_else(|| Error::InvalidData("Program header offset overflow".into()))?;
            let phdr_addr =
                Self::add_address(Self::add_address(main_base, e_phoff)?, entry_offset)?;
            self.process
                .read(Self::remote_address(phdr_addr)?, &mut phdr_buf[..phdr_size])?;
            let phdr: ProgramHeader = phdr_buf[..phdr_size]
                .pread_with(0, ctx)
                .map_err(invalid_elf)?;

            if phdr.p_type == PT_DYNAMIC {
                dynamic_addr = Some(if is_pie {
                    Self::add_address(main_base, phdr.p_vaddr)?
                } else {
                    phdr.p_vaddr
                });
                break;
            }
        }

        let dynamic_addr = dynamic_addr
            .ok_or_else(|| Error::InvalidData("PT_DYNAMIC segment not found".to_string()))?;

        tracing::debug!(
            target: "chronon::unwinder::native",
            "Found PT_DYNAMIC at 0x{:x}",
            dynamic_addr
        );

        // Step 4: Scan dynamic section for DT_DEBUG
        self.rendezvous_addr = self.find_dt_debug(dynamic_addr, ctx)?;
        tracing::debug!(
            target: "chronon::unwinder::native",
            "Found r_debug at 0x{:x}",
            self.rendezvous_addr
        );

        Ok(())
    }

    /// Find the main executable base address from /proc/[pid]/maps.
    fn find_main_executable_base(&self) -> Result<u64> {
        let maps_path = format!("/proc/{}/maps", self.pid);
        let maps_content = std::fs::read_to_string(&maps_path).map_err(Error::Io)?;

        let exe_path = format!("/proc/{}/exe", self.pid);
        let exe_target = std::fs::read_link(&exe_path)
            .map_err(Error::Io)?
            .to_string_lossy()
            .into_owned();
        let mappings =
            proc_maps_entries(&maps_content).map_err(|source| Error::ProcMapsParse { source })?;

        if !exe_target.is_empty() {
            if let Some(mapping) = mappings.iter().find(|mapping| {
                mapping.permissions.is_readable()
                    && mapping
                        .path()
                        .is_some_and(|path| path == std::path::Path::new(&exe_target))
            }) {
                return Ok(mapping.address_range.start as u64);
            }
        }

        if let Some(mapping) = mappings.iter().find(|mapping| {
            mapping.permissions.is_readable()
                && mapping.path().is_some_and(|path| {
                    path.is_absolute() && !path.to_string_lossy().contains(".so")
                })
        }) {
            return Ok(mapping.address_range.start as u64);
        }

        Err(Error::InvalidData(
            "Could not find main executable base address".to_string(),
        ))
    }

    /// Find `DT_DEBUG` in the dynamic section.
    fn find_dt_debug(&self, dynamic_addr: u64, ctx: Ctx) -> Result<u64> {
        const MAX_DYNAMIC_ENTRIES: usize = 4096;
        let dyn_size = Dyn::size(ctx.container);
        let mut buf = [0u8; goblin::elf64::dynamic::SIZEOF_DYN];
        let entry_size = u64::try_from(dyn_size)
            .map_err(|_| Error::InvalidData("Dynamic entry size overflow".into()))?;

        for i in 0..MAX_DYNAMIC_ENTRIES {
            let index = u64::try_from(i)
                .map_err(|_| Error::InvalidData("Dynamic entry index overflow".into()))?;
            let offset = index
                .checked_mul(entry_size)
                .ok_or_else(|| Error::InvalidData("Dynamic entry offset overflow".into()))?;
            let entry_addr = Self::add_address(dynamic_addr, offset)?;
            self.process
                .read(Self::remote_address(entry_addr)?, &mut buf[..dyn_size])?;
            let entry: Dyn = buf[..dyn_size].pread_with(0, ctx).map_err(invalid_elf)?;

            if entry.d_tag == DT_NULL {
                break;
            }

            if entry.d_tag == DT_DEBUG {
                return Ok(entry.d_val);
            }
        }

        Err(Error::InvalidData(
            "DT_DEBUG not found in dynamic section".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_process::MockProcess;

    #[test]
    fn test_linker_state_from_i32() {
        assert_eq!(LinkerState::from(0), LinkerState::Consistent);
        assert_eq!(LinkerState::from(1), LinkerState::Add);
        assert_eq!(LinkerState::from(2), LinkerState::Delete);
        assert_eq!(LinkerState::from(99), LinkerState::Consistent);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn test_r_debug_size() {
        let size = std::mem::size_of::<RDebug>();
        // r_debug: i32 + pad + u64 + u64 + i32 + pad + u64 = 40 bytes
        assert_eq!(size, 40);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn test_link_map_size() {
        let size = std::mem::size_of::<LinkMap>();
        // link_map: 5 * u64 = 40 bytes
        assert_eq!(size, 40);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn library_name_read_failure_is_reported() {
        let process = MockProcess::new(42);
        process.set_value(
            0x1000,
            RDebug {
                r_version: 1,
                _pad: 0,
                r_map: 0x2000,
                r_brk: 0,
                r_state: 0,
                _pad2: 0,
                r_ldbase: 0,
            },
        );
        process.set_value(
            0x2000,
            LinkMap {
                l_addr: 0x3000,
                l_name: 0x4000,
                l_ld: 0,
                l_next: 0,
                l_prev: 0,
            },
        );
        let reader = RDebugReader {
            pid: 42,
            process,
            rendezvous_addr: 0x1000,
        };

        assert!(matches!(
            reader.enumerate_libraries(),
            Err(Error::MemoryRead {
                address: 0x4000,
                ..
            })
        ));
    }
}

//! `r_debug` structure reading from live processes.
//!
//! Finds the `r_debug` rendezvous structure via:
//! 1. Find main executable base address from `/proc/<pid>/maps`
//! 2. Parse its ELF headers to find `PT_DYNAMIC` segment
//! 3. Scan dynamic section for `DT_DEBUG` entry
//! 4. Read `r_debug` at that address
//!
//! This module is only available on Linux.

use chronon_process::elf::{LinkMap, RDebug};
use chronon_process::proc_maps::proc_maps_entries;
use chronon_process::{Error, ProcessMemory, RemoteAddress, Result};
use goblin::container::Ctx;
use goblin::elf::dynamic::{Dyn, DT_DEBUG, DT_NULL};
use goblin::elf::header::ET_DYN;
use goblin::elf::program_header::{ProgramHeader, PT_DYNAMIC};
use goblin::elf::Elf;
use rustc_hash::FxHashSet;
use scroll::Pread;

use super::modules::{LinkMapImage, LinkMapReader};

/// Linker state from `r_debug.r_state`
#[derive(Debug, PartialEq)]
#[repr(i32)]
enum LinkerState {
    /// `RT_CONSISTENT` - safe to read `link_map`
    Consistent = 0,
    /// `RT_ADD` - library being added (dlopen in progress)
    Add = 1,
    /// `RT_DELETE` - library being removed (dlclose in progress)
    Delete = 2,
}

impl From<i32> for LinkerState {
    fn from(value: i32) -> Self {
        // The ABI defines only 0, 1, and 2. Unknown values use `Consistent`;
        // the bounded link-map walk still validates every address it reads.
        match value {
            1 => LinkerState::Add,
            2 => LinkerState::Delete,
            _ => LinkerState::Consistent,
        }
    }
}

fn invalid_elf(error: goblin::error::Error) -> Error {
    Error::BinaryParse {
        format: chronon_process::ObjectFormat::Elf,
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

    /// Create a new reader, finding `r_debug` via `DT_DEBUG`.
    ///
    /// # Errors
    /// Returns an error when the linker rendezvous cannot be located or read.
    pub fn new(pid: i32, process: P) -> Result<Self> {
        Self::try_new(pid, process)?
            .ok_or_else(|| Error::InvalidData("r_debug address is null".to_string()))
    }

    /// Return `None` if the dynamic loader has not set `DT_DEBUG` yet.
    ///
    /// # Errors
    /// Returns an error if the image has no rendezvous or a memory read fails.
    pub fn try_new(pid: i32, process: P) -> Result<Option<Self>> {
        let mut reader = Self {
            pid,
            process,
            rendezvous_addr: 0,
        };

        reader.find_rendezvous()?;
        if reader.rendezvous_addr == 0 {
            return Ok(None);
        }
        Ok(Some(reader))
    }

    /// Read current linker state.
    ///
    /// # Errors
    /// Returns an error if reading the `r_debug` structure fails.
    fn linker_state(&self) -> Result<LinkerState> {
        let r_debug = self.read_r_debug()?;
        Ok(LinkerState::from(r_debug.r_state))
    }

    /// Read the full `r_debug` structure.
    ///
    /// # Errors
    /// Returns an error if the rendezvous address was not found or reading memory fails.
    fn read_r_debug(&self) -> Result<RDebug> {
        if self.rendezvous_addr == 0 {
            return Err(Error::InvalidData("r_debug address not found".to_string()));
        }

        self.read_struct(self.rendezvous_addr)
    }

    fn read_link_map_next_inner(&self, addr: u64) -> Result<u64> {
        let link_map: LinkMap = self.read_struct(addr)?;
        Ok(link_map.l_next)
    }

    fn read_link_map_image_inner(&self, link_map: &LinkMap) -> Result<LinkMapImage> {
        let mut name = smallvec::SmallVec::new();
        if link_map.l_name != 0 {
            while name.len() < 4096 {
                let address = Self::add_address(link_map.l_name, name.len() as u64)?;
                let page_left = 4096 - (address as usize % 4096);
                let len = page_left.min(128).min(4096 - name.len());
                let mut bytes = [0u8; 128];
                self.process
                    .read(Self::remote_address(address)?, &mut bytes[..len])?;
                if let Some(end) = bytes[..len].iter().position(|&byte| byte == 0) {
                    name.extend_from_slice(&bytes[..end]);
                    return Ok(LinkMapImage {
                        load_bias: link_map.l_addr,
                        name,
                    });
                }
                name.extend_from_slice(&bytes[..len]);
            }
            return Err(Error::InvalidData(
                "link_map image name exceeds 4096 bytes".into(),
            ));
        }
        Ok(LinkMapImage {
            load_bias: link_map.l_addr,
            name,
        })
    }

    fn link_map_tail_inner(&self) -> Result<u64> {
        let r_debug = self.read_r_debug()?;
        let r_map = r_debug.r_map;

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
            let next = self.read_link_map_next_inner(current)?;
            if next == 0 {
                return Ok(current);
            }
            current = next;
        }

        // The bounded walk can return an interior entry when a valid link map
        // contains more than `max_entries` nodes.
        Ok(current)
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
        // `e_phentsize` is the target ABI stride. It can be larger than the
        // header fields decoded by this build.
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
                // PIE program-header addresses are relative to the mapped
                // image. ET_EXEC addresses are already absolute.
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

    /// Find the main executable base address from `/proc/<pid>/maps`.
    /// Prefer the exact `/proc/<pid>/exe` mapping. If it is absent, use the first
    /// readable, absolute mapping whose path does not look like a library.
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
    /// Scan at most 4,096 entries and reject a list without `DT_DEBUG`.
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

impl<P: ProcessMemory> LinkMapReader for RDebugReader<P> {
    fn is_consistent(&self) -> crate::Result<bool> {
        self.linker_state()
            .map(|state| state == LinkerState::Consistent)
            .map_err(crate::Error::from)
    }

    fn read_link_map(&self, addr: u64) -> crate::Result<LinkMap> {
        self.read_struct(addr).map_err(crate::Error::from)
    }

    fn read_link_map_image(&self, link_map: &LinkMap) -> crate::Result<LinkMapImage> {
        self.read_link_map_image_inner(link_map)
            .map_err(crate::Error::from)
    }

    fn link_map_tail(&self) -> crate::Result<u64> {
        self.link_map_tail_inner().map_err(crate::Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

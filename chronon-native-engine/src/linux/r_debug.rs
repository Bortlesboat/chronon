//! `r_debug` structure reading from live processes.
//!
//! Finds the `r_debug` rendezvous structure via:
//! 1. Find main executable base address from /proc/[pid]/maps
//! 2. Parse its ELF headers to find `PT_DYNAMIC` segment
//! 3. Scan dynamic section for `DT_DEBUG` entry
//! 4. Read `r_debug` at that address
//!
//! This module is only available on Linux.

use chronon_process::{Error, ProcessMemory, RemoteAddress, Result};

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
            // Unknown state treated as consistent (safe to read link_map)
            _ => LinkerState::Consistent,
        }
    }
}

/// struct `r_debug` - the legacy rendezvous structure used by the run-time
/// dynamic linker to communicate details of shared object loading to the debugger.
/// Source: glibc elf/link.h
#[cfg(target_pointer_width = "64")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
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
#[derive(Debug, Clone, Copy)]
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
#[derive(Debug, Clone, Copy)]
pub struct LinkMap {
    pub l_addr: u64, // Difference between address in ELF file and addresses in memory
    pub l_name: u64, // Absolute file name object was found in (char *)
    pub l_ld: u64,   // Dynamic section of the shared object (ElfW(Dyn) *)
    pub l_next: u64, // Chain of loaded objects (struct link_map *)
    pub l_prev: u64, // Chain of loaded objects (struct link_map *)
}

#[cfg(target_pointer_width = "32")]
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LinkMap {
    pub l_addr: u32, // Difference between address in ELF file and addresses in memory
    pub l_name: u32, // Absolute file name object was found in (char *)
    pub l_ld: u32,   // Dynamic section of the shared object (ElfW(Dyn) *)
    pub l_next: u32, // Chain of loaded objects (struct link_map *)
    pub l_prev: u32, // Chain of loaded objects (struct link_map *)
}

// ELF constants we need
const PT_DYNAMIC: u32 = 2;
const DT_NULL: i64 = 0;
const DT_DEBUG: i64 = 21;

/// Reader for `r_debug` from a live process.
///
/// This reader finds the `r_debug` structure by:
/// 1. Reading /proc/[pid]/maps to find the main executable base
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

    /// Create a new reader, finding `r_debug` via `DT_DEBUG`.
    ///
    /// Returns None if `r_debug` is not available (e.g., static binary).
    pub fn new(pid: i32, process: P) -> Option<Self> {
        let mut reader = Self {
            pid,
            process,
            rendezvous_addr: 0,
        };

        if reader.find_rendezvous().is_ok() && reader.rendezvous_addr != 0 {
            Some(reader)
        } else {
            None
        }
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
    /// Returns `true` if the linker state is `RT_CONSISTENT`, meaning it's safe
    /// to walk the `link_map` chain. Returns `false` if a `dlopen`/`dlclose` is
    /// in progress, or if reading the state fails.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        self.linker_state()
            .map(|s| s == LinkerState::Consistent)
            // Default to inconsistent when unreadable: prevents the module
            // manager from repeatedly reporting phantom changes due to stale
            // link-map pointers.
            .unwrap_or(false)
    }

    /// Read the full `r_debug` structure.
    ///
    /// # Errors
    /// Returns an error if the rendezvous address was not found or reading memory fails.
    pub fn read_r_debug(&self) -> Result<RDebug> {
        if self.rendezvous_addr == 0 {
            return Err(Error::InvalidData("r_debug address not found".to_string()));
        }

        let mut buf = [0u8; std::mem::size_of::<RDebug>()];
        let addr = Self::remote_address(self.rendezvous_addr)?;
        self.process.read(addr, &mut buf)?;
        // SAFETY: buf is exactly size_of::<RDebug>() bytes, fully initialized by read().
        // read_unaligned handles any alignment requirements. RDebug is a repr(C) POD type.
        Ok(unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<RDebug>()) })
    }

    /// Get the rendezvous address (for debugging).
    pub fn rendezvous_addr(&self) -> u64 {
        self.rendezvous_addr
    }

    /// Read the `l_next` pointer from a `link_map` entry at `addr`.
    pub fn read_link_map_next(&self, addr: u64) -> Result<u64> {
        let mut buf = [0u8; std::mem::size_of::<LinkMap>()];
        self.process.read(Self::remote_address(addr)?, &mut buf)?;
        let link_map: LinkMap = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<LinkMap>()) };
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
        let r_debug = self.read_r_debug()?;

        #[cfg(target_pointer_width = "64")]
        let r_map = r_debug.r_map;
        #[cfg(target_pointer_width = "32")]
        let r_map = r_debug.r_map as u64;

        if r_map == 0 {
            return Err(Error::InvalidData("r_map is NULL".to_string()));
        }

        let mut current = r_map;
        let max_entries = 1000;

        for _ in 0..max_entries {
            let next = self.read_link_map_next(current)?;
            if next == 0 {
                return Ok(current);
            }
            current = next;
        }

        // Safety limit hit, return last seen
        Ok(current)
    }

    /// Enumerate all loaded libraries from the `link_map` chain.
    ///
    /// Returns a vector of (`base_address`, path) for each loaded library.
    /// The first entry is typically the main executable (with empty path).
    /// # Errors
    /// Returns an error if reading the `r_debug` or `link_map` structures fails.
    pub fn enumerate_libraries(&self) -> Result<Vec<(u64, String)>> {
        let r_debug = self.read_r_debug()?;

        #[cfg(target_pointer_width = "64")]
        let r_map = r_debug.r_map;
        #[cfg(target_pointer_width = "32")]
        let r_map = r_debug.r_map as u64;

        if r_map == 0 {
            return Ok(Vec::new());
        }

        let mut libraries = Vec::new();
        let mut current = r_map;
        let max_entries = 1000; // Safety limit

        for _ in 0..max_entries {
            if current == 0 {
                break;
            }

            // Read link_map structure
            let mut buf = [0u8; std::mem::size_of::<LinkMap>()];
            let link_addr = Self::remote_address(current)?;
            self.process.read(link_addr, &mut buf)?;
            // SAFETY: buf is exactly size_of::<LinkMap>() bytes, fully initialized by read().
            // read_unaligned handles any alignment requirements. LinkMap is a repr(C) POD type.
            let link_map: LinkMap =
                unsafe { std::ptr::read_unaligned(buf.as_ptr().cast::<LinkMap>()) };

            #[cfg(target_pointer_width = "64")]
            let (l_addr, l_name, l_next) = (link_map.l_addr, link_map.l_name, link_map.l_next);
            #[cfg(target_pointer_width = "32")]
            let (l_addr, l_name, l_next) = (
                link_map.l_addr as u64,
                link_map.l_name as u64,
                link_map.l_next as u64,
            );

            let path = if l_name != 0 {
                self.read_c_string(l_name).unwrap_or_default()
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
            self.process
                .read(Self::remote_address(addr + offset)?, &mut byte)?;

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

        // Validate ELF magic
        if &ehdr_buf[0..4] != b"\x7FELF" {
            return Err(Error::InvalidData("Not a valid ELF file".to_string()));
        }

        // Get e_type, e_phoff, e_phentsize, e_phnum from header
        // e_type at offset 16 (u16): ET_EXEC=2, ET_DYN=3
        let e_type = u16::from_le_bytes(ehdr_buf[16..18].try_into().unwrap());
        let is_pie = e_type == 3; // ET_DYN

        // For ELF64: e_phoff at offset 32 (u64), e_phentsize at 54 (u16), e_phnum at 56 (u16)
        #[cfg(target_pointer_width = "64")]
        let (e_phoff, e_phentsize, e_phnum) = {
            let e_phoff = u64::from_le_bytes(ehdr_buf[32..40].try_into().unwrap());
            let e_phentsize = u16::from_le_bytes(ehdr_buf[54..56].try_into().unwrap());
            let e_phnum = u16::from_le_bytes(ehdr_buf[56..58].try_into().unwrap());
            (e_phoff, e_phentsize as usize, e_phnum as usize)
        };

        #[cfg(target_pointer_width = "32")]
        let (e_phoff, e_phentsize, e_phnum) = {
            let e_phoff = u32::from_le_bytes(ehdr_buf[28..32].try_into().unwrap()) as u64;
            let e_phentsize = u16::from_le_bytes(ehdr_buf[42..44].try_into().unwrap());
            let e_phnum = u16::from_le_bytes(ehdr_buf[44..46].try_into().unwrap());
            (e_phoff, e_phentsize as usize, e_phnum as usize)
        };

        tracing::debug!(
            target: "chronon::unwinder::native",
            "ELF type: {} (PIE={})",
            e_type,
            is_pie
        );

        // Step 3: Find PT_DYNAMIC segment
        let mut dynamic_addr: Option<u64> = None;

        for i in 0..e_phnum {
            let phdr_addr = main_base + e_phoff + (i * e_phentsize) as u64;
            let mut phdr_buf = [0u8; 56]; // ELF64 Phdr is 56 bytes
            self.process
                .read(Self::remote_address(phdr_addr)?, &mut phdr_buf)?;

            // p_type is at offset 0 (u32)
            let p_type = u32::from_le_bytes(phdr_buf[0..4].try_into().unwrap());

            if p_type == PT_DYNAMIC {
                // p_vaddr is at offset 16 for ELF64, offset 8 for ELF32
                #[cfg(target_pointer_width = "64")]
                {
                    let p_vaddr = u64::from_le_bytes(phdr_buf[16..24].try_into().unwrap());
                    // For ET_EXEC, p_vaddr is already the absolute address
                    // For ET_DYN (PIE), p_vaddr is relative to load base
                    dynamic_addr = Some(if is_pie { main_base + p_vaddr } else { p_vaddr });
                }
                #[cfg(target_pointer_width = "32")]
                {
                    let p_vaddr = u32::from_le_bytes(phdr_buf[8..12].try_into().unwrap());
                    dynamic_addr = Some(if is_pie {
                        main_base + p_vaddr as u64
                    } else {
                        p_vaddr as u64
                    });
                }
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
        self.rendezvous_addr = self.find_dt_debug(dynamic_addr)?;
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
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        // Find the first mapping of the main executable
        for line in maps_content.lines() {
            // Parse: address perms offset dev inode pathname
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 6 {
                continue;
            }

            let pathname = parts[5];

            if !exe_target.is_empty() && pathname == exe_target {
                if let Some(dash_pos) = parts[0].find('-') {
                    if let Ok(addr) = u64::from_str_radix(&parts[0][..dash_pos], 16) {
                        // Make sure it's a readable mapping (should be the first one)
                        if parts[1].starts_with('r') {
                            return Ok(addr);
                        }
                    }
                }
            }
        }

        // Fallback: try to find the first readable executable file that's not a .so
        for line in maps_content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 6 {
                continue;
            }

            let perms = parts[1];
            let pathname = parts[5];

            // Skip anonymous mappings and shared libraries
            if pathname.starts_with('[') || pathname.contains(".so") {
                continue;
            }

            if perms.starts_with('r') && pathname.starts_with('/') {
                if let Some(dash_pos) = parts[0].find('-') {
                    if let Ok(addr) = u64::from_str_radix(&parts[0][..dash_pos], 16) {
                        return Ok(addr);
                    }
                }
            }
        }

        Err(Error::InvalidData(
            "Could not find main executable base address".to_string(),
        ))
    }

    /// Find `DT_DEBUG` in the dynamic section.
    fn find_dt_debug(&self, dynamic_addr: u64) -> Result<u64> {
        const MAX_DYNAMIC_ENTRIES: usize = 4096;

        #[cfg(target_pointer_width = "64")]
        const DYN_SIZE: usize = 16; // Elf64_Dyn: d_tag (i64) + d_val (u64)
        #[cfg(target_pointer_width = "32")]
        const DYN_SIZE: usize = 8; // Elf32_Dyn: d_tag (i32) + d_val (u32)

        for i in 0..MAX_DYNAMIC_ENTRIES {
            let entry_addr = dynamic_addr + (i * DYN_SIZE) as u64;
            let mut buf = [0u8; DYN_SIZE];
            self.process
                .read(Self::remote_address(entry_addr)?, &mut buf)?;

            #[cfg(target_pointer_width = "64")]
            let (d_tag, d_val) = {
                let d_tag = i64::from_le_bytes(buf[0..8].try_into().unwrap());
                let d_val = u64::from_le_bytes(buf[8..16].try_into().unwrap());
                (d_tag, d_val)
            };

            #[cfg(target_pointer_width = "32")]
            let (d_tag, d_val) = {
                let d_tag = i32::from_le_bytes(buf[0..4].try_into().unwrap()) as i64;
                let d_val = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as u64;
                (d_tag, d_val)
            };

            if d_tag == DT_NULL {
                break;
            }

            if d_tag == DT_DEBUG {
                return Ok(d_val);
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

    #[test]
    fn test_linker_state_from_i32() {
        assert_eq!(LinkerState::from(0), LinkerState::Consistent);
        assert_eq!(LinkerState::from(1), LinkerState::Add);
        assert_eq!(LinkerState::from(2), LinkerState::Delete);
        assert_eq!(LinkerState::from(99), LinkerState::Consistent); // Unknown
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

use super::thread_state::{parse_arm_code_pointer_mask, ARM_PAC_MASK_SIZE};
use super::*;
use goblin::elf::program_header::PF_R;
use memmap2::MmapMut;

fn push_u64(data: &mut Vec<u8>, value: u64) {
    data.extend_from_slice(&value.to_ne_bytes());
}

#[test]
fn arm_code_pointer_mask_inverts_kernel_instruction_mask() {
    let instruction_mask = 0x007f_0000_0000_0000_u64;
    let mut data = 0_u64.to_ne_bytes().to_vec();
    data.extend_from_slice(&instruction_mask.to_ne_bytes());

    assert_eq!(
        parse_arm_code_pointer_mask(&data, NATIVE_ENDIAN).unwrap(),
        !instruction_mask
    );
}

#[test]
fn arm_code_pointer_mask_rejects_truncated_note() {
    let error = parse_arm_code_pointer_mask(&[0; ARM_PAC_MASK_SIZE - 1], NATIVE_ENDIAN)
        .expect_err("truncated PAC mask note must fail");

    assert!(matches!(error, Error::InvalidData(_)));
}

#[test]
fn duplicate_auxv_entries_preserve_last_value() {
    let mut data = Vec::new();
    push_u64(&mut data, AT_PAGESZ);
    push_u64(&mut data, 0x1000);
    push_u64(&mut data, AT_PAGESZ);
    push_u64(&mut data, 0x4000);
    push_u64(&mut data, libc::AT_NULL);
    push_u64(&mut data, 0);

    assert_eq!(
        CoreFileProcess::find_auxv_entry_in_descriptor(&data, AT_PAGESZ),
        Some(0x4000)
    );
}

fn single_nt_file_entry(offset_unit: u64, page_offset: u64, path: &str) -> Vec<u8> {
    let mut data = Vec::new();
    push_u64(&mut data, 1);
    push_u64(&mut data, offset_unit);
    push_u64(&mut data, 0x402000);
    push_u64(&mut data, 0x409000);
    push_u64(&mut data, page_offset);
    data.extend_from_slice(path.as_bytes());
    data.push(0);
    data
}

fn write_link_map(mmap: &mut MmapMut, offset: usize, link_map: LinkMap) {
    let bytes = bytemuck::bytes_of(&link_map);
    mmap[offset..offset + bytes.len()].copy_from_slice(bytes);
}

fn link_map(l_addr: u64, l_name: u64, l_next: u64) -> LinkMap {
    let mut link_map = <LinkMap as bytemuck::Zeroable>::zeroed();
    link_map.l_addr = l_addr;
    link_map.l_name = l_name;
    link_map.l_next = l_next;
    link_map
}

fn rendezvous_process_for_path(path: &Path) -> CoreFileProcess {
    const LINK_MAP_ADDR: u64 = 0x1000;
    const PATH_ADDR: u64 = 0x1100;

    let path_bytes = path.as_os_str().as_bytes();
    let mut mmap = MmapMut::map_anon(0x200).unwrap();
    write_link_map(&mut mmap, 0, link_map(0x4000, PATH_ADDR, 0));
    mmap[0x100..0x100 + path_bytes.len()].copy_from_slice(path_bytes);
    let process_mmap = mmap.make_read_only().unwrap();
    let segment = ProgramHeader {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: LINK_MAP_ADDR,
        p_paddr: 0,
        p_filesz: process_mmap.len() as u64,
        p_memsz: process_mmap.len() as u64,
        p_align: 0x1000,
    };
    CoreFileProcess {
        source_path: PathBuf::from("/tmp/test.core"),
        mmap: Arc::new(process_mmap),
        ctx: Ctx::new(goblin::container::CONTAINER, NATIVE_ENDIAN),
        segments: vec![segment],
        shared_libs: Vec::new(),
        elf_cache: RefCell::new(HashMap::new()),
        executable_path: None,
    }
}

fn captured_memory(bytes: &[u8], segments: Vec<ProgramHeader>) -> CoreFileProcess {
    let mut mmap = MmapMut::map_anon(bytes.len()).unwrap();
    mmap.copy_from_slice(bytes);
    CoreFileProcess {
        source_path: PathBuf::from("/tmp/test.core"),
        mmap: Arc::new(mmap.make_read_only().unwrap()),
        ctx: Ctx::new(goblin::container::CONTAINER, NATIVE_ENDIAN),
        segments,
        shared_libs: Vec::new(),
        elf_cache: RefCell::new(HashMap::new()),
        executable_path: None,
    }
}

fn captured_segment(address: u64, offset: u64, size: u64) -> ProgramHeader {
    ProgramHeader {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_vaddr: address,
        p_offset: offset,
        p_filesz: size,
        p_memsz: size,
        ..ProgramHeader::default()
    }
}

#[test]
fn captured_read_spans_adjacent_segments_at_distinct_file_offsets() {
    let process = captured_memory(
        b"efgh----abcd",
        vec![
            captured_segment(0x1000, 8, 4),
            captured_segment(0x1004, 0, 4),
        ],
    );
    let mut bytes = [0; 6];

    process.read_from_core(0x1001, &mut bytes).unwrap();

    assert_eq!(&bytes, b"bcdefg");
}

#[test]
fn captured_read_rejects_virtual_gaps() {
    let process = captured_memory(
        b"abcdwxyz",
        vec![
            captured_segment(0x1000, 0, 4),
            captured_segment(0x1008, 4, 4),
        ],
    );
    let mut bytes = [0; 8];

    let error = process.read_from_core(0x1000, &mut bytes).unwrap_err();

    assert!(matches!(
        error,
        Error::MemoryRead {
            address: 0x1004,
            size: 4,
            ..
        }
    ));
}

#[test]
fn captured_read_rejects_uncaptured_segment_tail() {
    let mut segment = captured_segment(0x1000, 0, 4);
    segment.p_memsz = 8;
    let process = captured_memory(b"abcd----", vec![segment]);

    for address in [0x1002, 0x1004] {
        let mut bytes = [0; 4];
        assert!(matches!(
            process.read_from_core(address, &mut bytes),
            Err(Error::MemoryRead {
                address: 0x1004,
                ..
            })
        ));
    }
}

#[test]
fn captured_read_rejects_truncated_or_overflowing_file_ranges() {
    for offset in [2, u64::MAX] {
        let process = captured_memory(b"abcd", vec![captured_segment(0x1000, offset, 4)]);
        let mut bytes = [0; 4];

        assert!(matches!(
            process.read_from_core(0x1000, &mut bytes),
            Err(Error::MemoryRead { .. })
        ));
    }
}

#[test]
fn captured_read_rejects_unmapped_and_overflowing_addresses() {
    let process = captured_memory(b"abcd", vec![captured_segment(u64::MAX - 1, 0, 4)]);

    for address in [0, u64::MAX - 1] {
        let mut bytes = [0; 4];
        assert!(matches!(
            process.read_from_core(address, &mut bytes),
            Err(Error::MemoryRead { .. })
        ));
    }
}

#[test]
fn captured_read_does_not_substitute_backing_file_state() {
    use crate::{ProcessMemory, RemoteAddress};

    let path = PathBuf::from("/tmp/registry.so");
    let mut segment = captured_segment(0x1000, 0, 0);
    segment.p_memsz = 4;
    let mut process = captured_memory(b"----", vec![segment]);
    process.shared_libs.push(SharedLibrary::Mapping {
        path: path.clone(),
        avma_range: 0x1000..0x1004,
        file_offset: 0,
        page_size: 0x1000,
    });
    let mut mmap = MmapMut::map_anon(4).unwrap();
    mmap.copy_from_slice(b"disk");
    process.elf_cache.borrow_mut().insert(
        path,
        CachedElf {
            mmap: mmap.make_read_only().unwrap(),
            load_segments: Vec::new(),
        },
    );
    let mut bytes = [0; 4];
    process
        .read(RemoteAddress::new(0x1000), &mut bytes)
        .unwrap();
    assert_eq!(&bytes, b"disk");

    assert!(matches!(
        process.read_from_core(0x1000, &mut bytes),
        Err(Error::MemoryRead {
            address: 0x1000,
            size: 4,
            ..
        })
    ));
}

#[test]
fn nt_file_page_size_prefers_auxv_when_offset_unit_is_one() {
    assert_eq!(nt_file_target_page_size(1, Some(0x1000)), 0x1000);
}

#[test]
fn nt_file_page_size_preserves_large_target_pages_from_auxv() {
    assert_eq!(nt_file_target_page_size(1, Some(0x10000)), 0x10000);
}

#[test]
fn nt_file_page_size_uses_offset_unit_when_auxv_is_missing() {
    assert_eq!(nt_file_target_page_size(0x1000, None), 0x1000);
}

#[test]
fn nt_file_page_size_falls_back_for_non_page_units() {
    assert_eq!(nt_file_target_page_size(1, None), DEFAULT_CORE_PAGE_SIZE);
    assert_eq!(nt_file_target_page_size(1, Some(1)), DEFAULT_CORE_PAGE_SIZE);
    assert_eq!(
        nt_file_target_page_size(0x200, None),
        DEFAULT_CORE_PAGE_SIZE
    );
    assert_eq!(
        nt_file_target_page_size(0x20000, None),
        DEFAULT_CORE_PAGE_SIZE
    );
}

#[test]
fn nt_file_parse_keeps_offset_unit_separate_from_mapping_page_size() {
    let data = single_nt_file_entry(1, 0x2000, "/tmp/example_program");

    let libs =
        CoreFileProcess::parse_shared_libraries_from_nt_file(&data, 1, 0x10000, NATIVE_ENDIAN)
            .unwrap();

    let [SharedLibrary::Mapping {
        path,
        avma_range,
        file_offset,
        page_size,
    }] = libs.as_slice()
    else {
        panic!("expected one NT_FILE mapping");
    };
    assert_eq!(path, Path::new("/tmp/example_program"));
    assert_eq!(*file_offset, 0x2000);
    assert_eq!(*page_size, 0x10000);
    assert_eq!(*avma_range, 0x402000..0x409000);
}

#[test]
fn nt_file_parse_preserves_mapping_order_and_partial_names() {
    for endian in [scroll::Endian::Little, scroll::Endian::Big] {
        for names in [
            b"/tmp/\xff.so\0\0/tmp/\xff.so".as_slice(),
            b"/tmp/\xff.so\0\0/tmp/\xff.so\0",
        ] {
            let entries = [
                [0x1000, 0x2000, 3],
                [0x2000, 0x3000, u64::MAX],
                [0x3000, 0x4000, 5],
                [0x4000, 0x5000, u64::MAX],
            ];
            let mut data = Vec::new();
            for value in [entries.len() as u64, 2]
                .into_iter()
                .chain(entries.into_iter().flatten())
            {
                let bytes = match endian {
                    scroll::Endian::Little => value.to_le_bytes(),
                    scroll::Endian::Big => value.to_be_bytes(),
                };
                data.extend_from_slice(&bytes);
            }
            let entries_end = data.len();
            data.extend_from_slice(names);

            let libraries =
                CoreFileProcess::parse_shared_libraries_from_nt_file(&data, 2, 0x1000, endian)
                    .unwrap();
            assert_eq!(libraries.len(), 2);
            for (library, (start, expected_offset)) in
                libraries.iter().zip([(0x1000, 6), (0x3000, 10)])
            {
                let SharedLibrary::Mapping {
                    path,
                    avma_range,
                    file_offset,
                    page_size,
                } = library
                else {
                    panic!("expected an NT_FILE mapping");
                };
                assert_eq!(path.as_os_str().as_bytes(), b"/tmp/\xff.so");
                assert_eq!(*avma_range, start..start + 0x1000);
                assert_eq!(*file_offset, expected_offset);
                assert_eq!(*page_size, 0x1000);
            }

            let error = CoreFileProcess::parse_shared_libraries_from_nt_file(
                &data[..entries_end - 1],
                2,
                0x1000,
                endian,
            )
            .unwrap_err();
            assert!(
                matches!(error, Error::InvalidData(message) if message == "NT_FILE entries truncated")
            );
        }
    }
}

#[test]
fn nt_file_parse_rejects_zero_offset_unit() {
    let data = single_nt_file_entry(0, 1, "/tmp/lib.so");

    let err =
        nt_file_offset_unit(&data, NATIVE_ENDIAN).expect_err("zero offset unit must be rejected");

    assert!(matches!(err, Error::InvalidData(msg) if msg.contains("offset unit is zero")));
}

#[test]
fn nt_file_parse_rejects_file_offset_overflow() {
    let data = single_nt_file_entry(2, u64::MAX, "/tmp/lib.so");

    let err = CoreFileProcess::parse_shared_libraries_from_nt_file(&data, 2, 0x1000, NATIVE_ENDIAN)
        .expect_err("file offset overflow must be rejected");

    assert!(matches!(err, Error::InvalidData(msg) if msg.contains("overflows")));
}

#[test]
fn failed_rendezvous_walk_does_not_pollute_modules() {
    const FIRST_LINK_MAP: u64 = 0x1000;
    const SECOND_LINK_MAP: u64 = 0x1100;

    let mut mmap = MmapMut::map_anon(0x200).unwrap();
    write_link_map(&mut mmap, 0, link_map(0x4000, 0, SECOND_LINK_MAP));
    write_link_map(&mut mmap, 0x100, link_map(0x8000, 0, SECOND_LINK_MAP));
    let process_mmap = mmap.make_read_only().unwrap();
    let segment = ProgramHeader {
        p_type: PT_LOAD,
        p_flags: PF_R,
        p_offset: 0,
        p_vaddr: FIRST_LINK_MAP,
        p_paddr: 0,
        p_filesz: process_mmap.len() as u64,
        p_memsz: process_mmap.len() as u64,
        p_align: 0x1000,
    };
    let process = CoreFileProcess {
        source_path: PathBuf::from("/tmp/test.core"),
        mmap: Arc::new(process_mmap),
        ctx: Ctx::new(goblin::container::CONTAINER, NATIVE_ENDIAN),
        segments: vec![segment],
        shared_libs: Vec::new(),
        elf_cache: RefCell::new(HashMap::new()),
        executable_path: Some(PathBuf::from("/tmp/rendezvous-entry")),
    };

    let error = process
        .walk_link_map(FIRST_LINK_MAP)
        .expect_err("cyclic rendezvous must fail");
    assert!(matches!(error, Error::InvalidData(message) if message.contains("cycle")));

    assert!(process.shared_libs.is_empty());
}

#[test]
fn rendezvous_walk_keeps_library_with_missing_backing_file() {
    const LINK_MAP_ADDR: u64 = 0x1000;
    let parent = tempfile::tempdir().unwrap();
    let missing_path = parent.path().join("missing-library.so");
    let process = rendezvous_process_for_path(&missing_path);

    let libraries = process.walk_link_map(LINK_MAP_ADDR).unwrap();

    assert!(matches!(
        libraries.as_slice(),
        [SharedLibrary::Rendezvous {
            path,
            load_bias: 0x4000,
            avma_end: None,
        }] if path == &missing_path
    ));
}

#[test]
fn rendezvous_walk_keeps_library_with_unusable_backing_file() {
    const LINK_MAP_ADDR: u64 = 0x1000;
    let parent = tempfile::tempdir().unwrap();
    let unusable_path = parent.path().join("replaced-library.so");
    std::fs::write(&unusable_path, b"not an ELF image").unwrap();
    let process = rendezvous_process_for_path(&unusable_path);

    let libraries = process.walk_link_map(LINK_MAP_ADDR).unwrap();

    assert!(matches!(
        libraries.as_slice(),
        [SharedLibrary::Rendezvous {
            path,
            load_bias: 0x4000,
            avma_end: None,
        }] if path == &unusable_path
    ));
}

#[test]
fn rendezvous_walk_preserves_non_utf8_library_path() {
    const LINK_MAP_ADDR: u64 = 0x1000;
    let parent = tempfile::tempdir().unwrap();
    let path = parent
        .path()
        .join(OsString::from_vec(b"lib-\xff.so".to_vec()));
    let process = rendezvous_process_for_path(&path);

    let libraries = process.walk_link_map(LINK_MAP_ADDR).unwrap();

    assert!(matches!(
        libraries.as_slice(),
        [SharedLibrary::Rendezvous {
            path: library_path,
            load_bias: 0x4000,
            avma_end: None,
        }] if library_path == &path
    ));
}

#[test]
fn library_fallback_uses_mapping_offsets_and_rendezvous_load_bias() {
    use crate::{ProcessMemory, RemoteAddress};

    let path = PathBuf::from("/tmp/library-fallback.so");
    let mut process = rendezvous_process_for_path(&path);
    let mut mmap = MmapMut::map_anon(0x200).unwrap();
    mmap[0x100..0x104].copy_from_slice(b"data");
    process.elf_cache.borrow_mut().insert(
        path.clone(),
        CachedElf {
            mmap: mmap.make_read_only().unwrap(),
            load_segments: vec![ProgramHeader {
                p_type: PT_LOAD,
                p_offset: 0x100,
                p_vaddr: 0x2000,
                p_filesz: 4,
                p_memsz: 4,
                ..ProgramHeader::default()
            }],
        },
    );

    for library in [
        SharedLibrary::Mapping {
            path: path.clone(),
            avma_range: 0x6000..0x6004,
            file_offset: 0x100,
            page_size: 0x1000,
        },
        SharedLibrary::Rendezvous {
            path: path.clone(),
            load_bias: 0x4000,
            avma_end: Some(0x6004),
        },
    ] {
        process.shared_libs = vec![library];
        let mut buf = [0; 4];
        process.read(RemoteAddress::new(0x6000), &mut buf).unwrap();
        assert_eq!(&buf, b"data");
        assert!(process.read(RemoteAddress::new(0x6004), &mut buf).is_err());
    }

    process.shared_libs = vec![SharedLibrary::Rendezvous {
        path,
        load_bias: 0x4000,
        avma_end: None,
    }];
    let mut buf = [0; 4];
    assert!(process.read(RemoteAddress::new(0x6000), &mut buf).is_err());
}

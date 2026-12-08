use super::*;
use crate::linux::test_fixtures::{fake_exec_section_info, fake_hard_case_section_info};
use crate::linux::MappingBacking;
use chronon_process::LinuxProcess;

fn elf_section_source(path: &str, maps: &str) -> Result<ElfSectionSource> {
    let manager = ModuleManager::with_modules(ModuleManager::parse_maps(maps)?)?;
    manager.elf_section_source(Path::new(path))
}

#[test]
fn test_parse_maps_line() {
    // Test executable mapping
    let line =
        "7f1234560000-7f1234570000 r-xp 00001000 08:01 12345 /lib/x86_64-linux-gnu/libc.so.6";
    let module = ModuleManager::parse_maps_line(line).unwrap();
    let expected = ModuleInfo {
        name: "libc.so.6".to_string(),
        path: PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
        avma_range: 0x7f12_3456_0000..0x7f12_3457_0000,
        image_base: None,
        file_off_start: 0x1000,
        is_python: false,
        is_executable: true,
        backing: MappingBacking::Linked,
        file_identity: Some(stackpulse_jit::FileIdentity {
            device: libc::makedev(8, 1),
            inode: 12345,
        }),
        section_info: None,
    };
    assert_eq!(module, expected);

    let line = "7f5678900000-7f5678a00000 r-xp 00000000 08:01 12345 /usr/lib/libpython3.12.so.1.0";
    let module = ModuleManager::parse_maps_line(line).unwrap();
    let expected = ModuleInfo {
        name: "libpython3.12.so.1.0".to_string(),
        path: PathBuf::from("/usr/lib/libpython3.12.so.1.0"),
        avma_range: 0x7f56_7890_0000..0x7f56_78a0_0000,
        image_base: None,
        file_off_start: 0,
        is_python: false,
        is_executable: true,
        backing: MappingBacking::Linked,
        file_identity: Some(stackpulse_jit::FileIdentity {
            device: libc::makedev(8, 1),
            inode: 12345,
        }),
        section_info: None,
    };
    assert_eq!(module, expected);

    // Test anonymous mapping (should be skipped)
    let line = "7f9999900000-7f9999a00000 r-xp 00000000 00:00 0 [heap]";
    assert!(ModuleManager::parse_maps_line(line).is_none());
}

#[test]
fn test_parse_maps_line_handles_path_with_spaces() {
    let line = "7fa000000000-7fa000010000 r-xp 00000000 08:01 1 /opt/My App/lib/libfoo.so";
    let module = ModuleManager::parse_maps_line(line).unwrap();
    assert_eq!(module.path, PathBuf::from("/opt/My App/lib/libfoo.so"));
    assert_eq!(module.name, "libfoo.so");
}

#[test]
fn test_parse_maps_line_strips_deleted_suffix() {
    let line = "7fa000000000-7fa000010000 r-xp 00000000 08:01 1 /tmp/libstale.so (deleted)";
    let module = ModuleManager::parse_maps_line(line).unwrap();
    assert_eq!(module.path, PathBuf::from("/tmp/libstale.so"));
    assert_eq!(module.name, "libstale.so");
    assert_eq!(module.backing, MappingBacking::Deleted);
}

#[test]
fn test_parse_maps_multiple_segments() {
    // Test parsing multiple segments from the same library
    // This simulates a typical shared library with multiple mappings
    // Real-world example: libpython3.13.so.1.0 segments
    // Parsing should keep tight mapping ranges and leave image-base
    // resolution for the ELF correlation step.
    let lines = [
        "7fbecf400000-7fbecf43a000 r--p 00000000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
        "7fbecf43a000-7fbecf703000 r-xp 0003a000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
        "7fbecf703000-7fbecf862000 r--p 00303000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
        "7fbecf862000-7fbecf8b0000 r--p 00462000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
        "7fbecf8b0000-7fbecf930000 rw-p 004b0000 00:1d 4526268 /usr/lib/libpython3.13.so.1.0",
    ];

    let modules: Vec<_> = lines
        .iter()
        .filter_map(|l| ModuleManager::parse_maps_line(l))
        .collect();
    assert_eq!(modules.len(), 5);

    for module in &modules {
        assert_eq!(
            module.image_base, None,
            "parse_maps_line should not guess image bases before ELF correlation"
        );
    }

    // Check the ranges are correct
    assert_eq!(modules[0].avma_range, 0x7fbe_cf40_0000..0x7fbe_cf43_a000);
    assert_eq!(modules[1].avma_range, 0x7fbe_cf43_a000..0x7fbe_cf70_3000);
    assert_eq!(modules[4].avma_range, 0x7fbe_cf8b_0000..0x7fbe_cf93_0000);

    // All should have same path
    let path = PathBuf::from("/usr/lib/libpython3.13.so.1.0");
    for module in &modules {
        assert_eq!(module.path, path);
    }
}

#[test]
fn deleted_image_source_uses_the_zero_offset_mapping() {
    let maps = concat!(
        "7f0000000000-7f0000080000 r--p 00000000 08:01 1 /tmp/libpython.so (deleted)\n",
        "7f0000080000-7f0000311000 r-xp 00080000 08:01 1 /tmp/libpython.so (deleted)\n",
        "7f0000480000-7f00004cd000 r--p 0047f000 08:01 1 /tmp/libpython.so (deleted)\n",
    );
    assert_eq!(
        elf_section_source("/tmp/libpython.so", maps).unwrap(),
        ElfSectionSource::MappedMemory {
            header_avma: 0x7f00_0000_0000,
        }
    );
}

#[test]
fn deleted_image_source_rejects_two_zero_offset_mappings() {
    let maps = concat!(
        "7f0000000000-7f0000010000 r--p 00000000 08:01 1 /tmp/libsame.so (deleted)\n",
        "7f0000100000-7f0000110000 r--p 00000000 08:01 2 /tmp/libsame.so (deleted)\n",
    );
    let error = elf_section_source("/tmp/libsame.so", maps).unwrap_err();
    assert_eq!(
        error.to_string(),
        "module ELF unwind metadata loading: multiple mapped images share /tmp/libsame.so"
    );
}

#[test]
fn linked_image_source_allows_two_loads_of_one_file() {
    let maps = concat!(
        "7f0000000000-7f0000010000 r--p 00000000 08:01 1 /tmp/libsame.so\n",
        "7f0000100000-7f0000110000 r--p 00000000 08:01 1 /tmp/libsame.so\n",
    );
    assert_eq!(
        elf_section_source("/tmp/libsame.so", maps).unwrap(),
        ElfSectionSource::File {
            header_avma: Some(0x7f00_0000_0000),
        }
    );
    let different_image = maps.replacen("08:01 1", "08:01 2", 1);
    assert!(elf_section_source("/tmp/libsame.so", &different_image).is_err());
}

#[test]
fn linked_image_source_allows_missing_header_mapping() {
    let maps = "7f0000010000-7f0000020000 r-xp 00010000 08:01 1 /tmp/libpartial.so\n";

    assert_eq!(
        elf_section_source("/tmp/libpartial.so", maps).unwrap(),
        ElfSectionSource::File { header_avma: None }
    );
}

#[test]
fn runtime_image_base_selects_one_of_two_loads_of_the_same_image() {
    let path = PathBuf::from("/tmp/arbitrarily-renamed-runtime.so");
    let first_image = ModuleImageBase::new(0x1000, 0);
    let second_image = ModuleImageBase::new(0x5000, 0);
    let module = |range, image_base| ModuleInfo {
        name: "arbitrarily-renamed-runtime.so".into(),
        path: path.clone(),
        avma_range: range,
        image_base: Some(image_base),
        file_off_start: 0,
        is_python: false,
        is_executable: true,
        backing: MappingBacking::Linked,
        file_identity: None,
        section_info: None,
    };
    let mut manager = ModuleManager::with_modules(vec![
        module(0x1000..0x2000, first_image),
        module(0x2000..0x3000, first_image),
        module(0x5000..0x6000, second_image),
        module(0x6000..0x7000, second_image),
    ])
    .unwrap();

    manager.mark_python_runtime_image(second_image);

    let python_images: Vec<_> = manager
        .modules()
        .iter()
        .map(|module| module.is_python)
        .collect();
    assert_eq!(python_images, [false, false, true, true]);
}

#[test]
fn test_parse_maps_with_gap() {
    // Test segments with a gap between them (non-contiguous mappings)
    // This validates the per-mapping approach: each mapping should produce
    // its own Module with a tight avma_range, and no range should span the gap.
    // Simulated library with a gap between segments
    let lines = [
        "7f0000000000-7f0000010000 r--p 00000000 08:01 12345 /lib/libtest.so",
        "7f0000010000-7f0000020000 r-xp 00010000 08:01 12345 /lib/libtest.so",
        // Gap: 7f0000020000-7f0000030000 is unmapped (could have another library!)
        "7f0000030000-7f0000040000 r--p 00030000 08:01 12345 /lib/libtest.so",
    ];

    let modules: Vec<_> = lines
        .iter()
        .filter_map(|l| ModuleManager::parse_maps_line(l))
        .collect();
    assert_eq!(modules.len(), 3);

    for module in &modules {
        assert_eq!(module.image_base, None);
    }

    // Each module should have its own tight avma_range (no gap spanning)
    assert_eq!(modules[0].avma_range, 0x7f00_0000_0000..0x7f00_0001_0000);
    assert_eq!(modules[1].avma_range, 0x7f00_0001_0000..0x7f00_0002_0000);
    assert_eq!(modules[2].avma_range, 0x7f00_0003_0000..0x7f00_0004_0000);

    // Verify that no single module's range spans the gap
    // The gap is 0x7f0000020000..0x7f0000030000
    let gap_start = 0x7f00_0002_0000_u64;
    let gap_end = 0x7f00_0003_0000_u64;
    for module in &modules {
        // But we need to be more precise: no module should SPAN the gap (start before, end after)
        let spans_gap = module.avma_range.start < gap_start && module.avma_range.end > gap_end;
        assert!(
            !spans_gap,
            "Module range {:x}..{:x} should not span gap {:x}..{:x}",
            module.avma_range.start, module.avma_range.end, gap_start, gap_end
        );
        // Each module's range should be entirely outside the gap, or at its boundaries
        let outside_gap = module.avma_range.end <= gap_start || module.avma_range.start >= gap_end;
        assert!(
            outside_gap,
            "Module range {:x}..{:x} should not overlap with gap {:x}..{:x}",
            module.avma_range.start, module.avma_range.end, gap_start, gap_end
        );
    }
}

#[test]
fn test_cached_elf_sections_survive_for_live_paths() {
    let kept = PathBuf::from("/lib/libkept.so");
    let removed = PathBuf::from("/lib/libremoved.so");
    let mut modules = vec![ModuleInfo {
        name: "libkept.so".into(),
        path: kept.clone(),
        avma_range: 0x7000..0x8000,
        image_base: None,
        file_off_start: 0,
        is_python: false,
        is_executable: true,
        backing: MappingBacking::Linked,
        file_identity: None,
        section_info: None,
    }];

    let mut mgr = ModuleManager::with_modules(Vec::new()).unwrap();
    mgr.elf_cache.insert(kept.clone(), fake_exec_section_info());
    mgr.elf_cache
        .insert(removed.clone(), fake_exec_section_info());

    mgr.retain_elf_cache_for_modules(&modules);
    mgr.apply_cached_section_info(&mut modules);

    assert!(mgr.elf_cache.contains_key(&kept));
    assert!(!mgr.elf_cache.contains_key(&removed));
    assert!(modules[0].section_info.is_some());
    assert_eq!(modules[0].image_base, Some(ModuleImageBase::new(0x7000, 0)));
}

#[test]
fn test_lazy_framehop_loads_only_matching_path() {
    let matching = PathBuf::from("/lib/libmatch.so");
    let untouched = PathBuf::from("/lib/libuntouched.so");
    let modules = vec![
        ModuleInfo {
            name: "libmatch.so".into(),
            path: matching.clone(),
            avma_range: 0x1000..0x2000,
            image_base: None,
            file_off_start: 0,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
        ModuleInfo {
            name: "libmatch.so".into(),
            path: matching.clone(),
            avma_range: 0x2000..0x3000,
            image_base: None,
            file_off_start: 0x1000,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
        ModuleInfo {
            name: "libmatch.so".into(),
            path: matching.clone(),
            avma_range: 0x4000..0x5000,
            image_base: None,
            file_off_start: 0x3000,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
        ModuleInfo {
            name: "libuntouched.so".into(),
            path: untouched.clone(),
            avma_range: 0x6000..0x7000,
            image_base: None,
            file_off_start: 0,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
    ];

    let mut mgr = ModuleManager::with_modules(modules).unwrap();
    mgr.elf_cache
        .insert(matching.clone(), fake_exec_section_info());
    mgr.elf_cache
        .insert(untouched.clone(), fake_exec_section_info());

    let result = mgr.ensure_unwind_modules_for_address(0x1800);

    assert_eq!(result.metadata_path.as_deref(), Some(matching.as_path()));
    let (path, modules) = result.path_modules.expect("modules loaded");
    assert_eq!(path, matching);
    assert_eq!(modules.len(), 3);
    assert_eq!(modules[0].avma_range(), (0x1000..0x2000));
    assert_eq!(modules[1].avma_range(), (0x2000..0x3000));
    assert_eq!(modules[2].avma_range(), (0x4000..0x5000));
    assert!(modules.iter().all(|module| module.base_avma() == 0x1000));
    assert!(mgr.framehop_attempted_paths.contains(&matching));
    assert!(!mgr.framehop_attempted_paths.contains(&untouched));
    assert!(mgr
        .modules
        .iter()
        .filter(|module| module.path == matching)
        .all(|module| {
            module.image_base == Some(ModuleImageBase::new(0x1000, 0))
                && module.section_info.is_some()
        }));
    assert!(mgr
        .modules
        .iter()
        .find(|module| module.path == untouched)
        .unwrap()
        .section_info
        .is_none());
}

#[test]
fn test_lazy_framehop_uses_resolved_image_base() {
    let path = PathBuf::from("/lib/libxul.so");
    let modules = vec![ModuleInfo {
        name: "libxul.so".into(),
        path: path.clone(),
        avma_range: 0x55d6_0538_4000..0x55d6_062e_1000,
        image_base: Some(ModuleImageBase::new(0x55d6_03ec_7000, 0)),
        file_off_start: 0x14bd000,
        is_python: false,
        is_executable: true,
        backing: MappingBacking::Linked,
        file_identity: None,
        section_info: None,
    }];
    let mut manager = ModuleManager::with_modules(modules).unwrap();
    manager
        .elf_cache
        .insert(path, fake_hard_case_section_info());

    let result = manager.ensure_unwind_modules_for_address(0x55d6_0538_4000);
    let (_, modules) = result.path_modules.expect("module loaded");

    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].base_avma(), 0x55d6_03ec_6000);
}

#[test]
fn test_lazy_framehop_load_failure_leaves_metadata_unset_and_memoizes_path() {
    let path = PathBuf::from("/definitely/missing/libmissing.so");
    let modules = vec![
        ModuleInfo {
            name: "libmissing.so".into(),
            path: path.clone(),
            avma_range: 0x1000..0x2000,
            image_base: None,
            file_off_start: 0,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
        ModuleInfo {
            name: "libmissing.so".into(),
            path: path.clone(),
            avma_range: 0x3000..0x4000,
            image_base: None,
            file_off_start: 0x2000,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
    ];
    let mut mgr = ModuleManager::with_modules(modules).unwrap();

    let first = mgr.ensure_unwind_modules_for_address(0x1800);

    assert!(first.path_modules.is_none());
    assert!(first.metadata_path.is_none());
    assert!(mgr.framehop_attempted_paths.contains(&path));
    assert!(mgr
        .modules
        .iter()
        .all(|module| { module.image_base.is_none() && module.section_info.is_none() }));

    mgr.elf_cache.insert(path, fake_exec_section_info());
    let second = mgr.ensure_unwind_modules_for_address(0x3800);

    assert!(second.path_modules.is_none());
    assert!(second.metadata_path.is_none());
    assert_eq!(
        mgr.attempted_mappings.recent.as_slice(),
        &[0x1000..0x2000, 0x3000..0x4000]
    );
}

#[test]
fn cold_mapping_indices_expire_with_the_module_table() {
    fn mappings(path: &str) -> SortedModules<ModuleInfo> {
        let modules = (0..74)
            .map(|start| {
                let end = start + 1;
                ModuleManager::parse_maps_line(&format!("{start:x}-{end:x} r-xp 0 08:01 1 {path}"))
                    .unwrap()
            })
            .collect();
        SortedModules::new(modules).unwrap()
    }

    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(-1), None);
    mgr.replace_modules(mappings("/old.so"));
    for addr in 0..74 {
        assert!(mgr.attempted_mappings.visit(&mgr.modules, addr).is_some());
    }
    // Both entries have left the hot ring and lie in different bitmap words.
    for addr in [63, 64] {
        assert!(mgr.attempted_mappings.visit(&mgr.modules, addr).is_none());
    }
    assert!(!mgr.attempted_mappings.recent.spilled());

    mgr.replace_modules(mappings("/new.so"));
    // The old hot ranges still belong to framehop until the refresh succeeds.
    assert!(mgr.attempted_mappings.visit(&mgr.modules, 8).is_some());
    assert!(mgr.attempted_mappings.visit(&mgr.modules, 64).is_none());
}

#[test]
fn test_lazy_framehop_address_in_gap_does_not_load() {
    let path = PathBuf::from("/lib/libgap.so");
    let modules = vec![
        ModuleInfo {
            name: "libgap.so".into(),
            path: path.clone(),
            avma_range: 0x1000..0x2000,
            image_base: None,
            file_off_start: 0,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
        ModuleInfo {
            name: "libgap.so".into(),
            path: path.clone(),
            avma_range: 0x4000..0x5000,
            image_base: None,
            file_off_start: 0x3000,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
    ];

    let mut mgr = ModuleManager::with_modules(modules).unwrap();
    mgr.elf_cache.insert(path, fake_exec_section_info());

    let result = mgr.ensure_unwind_modules_for_address(0x2800);

    assert!(result.path_modules.is_none());
    assert!(result.metadata_path.is_none());
    assert!(mgr.framehop_attempted_paths.is_empty());
}

#[test]
fn test_lazy_framehop_skips_non_executable_mapping() {
    let path = PathBuf::from("/lib/libdata.so");
    let modules = vec![ModuleInfo {
        name: "libdata.so".into(),
        path: path.clone(),
        avma_range: 0x1000..0x2000,
        image_base: Some(ModuleImageBase::new(0x1000, 0)),
        file_off_start: 0,
        is_python: false,
        is_executable: false,
        backing: MappingBacking::Linked,
        file_identity: None,
        section_info: Some(fake_exec_section_info()),
    }];
    let mut mgr = ModuleManager::with_modules(modules).unwrap();

    let result = mgr.ensure_unwind_modules_for_address(0x1800);

    assert!(result.path_modules.is_none());
    assert!(result.metadata_path.is_none());
    assert!(!mgr.framehop_attempted_paths.contains(&path));
}

#[test]
fn test_find_module_uses_sorted_address_lookup() {
    let modules = vec![
        ModuleInfo {
            name: "liblate.so".into(),
            path: PathBuf::from("/lib/liblate.so"),
            avma_range: 0x5000..0x6000,
            image_base: None,
            file_off_start: 0,
            is_python: false,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
        ModuleInfo {
            name: "libearly.so".into(),
            path: PathBuf::from("/lib/libearly.so"),
            avma_range: 0x1000..0x2000,
            image_base: None,
            file_off_start: 0,
            is_python: true,
            is_executable: true,
            backing: MappingBacking::Linked,
            file_identity: None,
            section_info: None,
        },
    ];
    let mgr = ModuleManager::with_modules(modules).unwrap();

    assert_eq!(
        mgr.find_module(0x1800).map(|module| module.name.as_str()),
        Some("libearly.so")
    );
    assert!(mgr.find_module(0x3000).is_none());
    assert_eq!(
        mgr.find_module(0x5800).map(|module| module.name.as_str()),
        Some("liblate.so")
    );
    assert!(mgr.is_python_address(0x1800));
    assert!(!mgr.is_python_address(0x5800));
}

struct MockLinkMapReader {
    consistent: bool,
    tail: Option<u64>,
    next_for_tail: Option<u64>,
    next_read_succeeds: bool,
}

impl LinkMapReader for MockLinkMapReader {
    fn is_consistent(&self) -> Result<bool> {
        Ok(self.consistent)
    }

    fn read_link_map(&self, _addr: u64) -> Result<LinkMap> {
        if self.next_read_succeeds {
            self.next_for_tail
                .map(|next| {
                    let mut link_map = <LinkMap as bytemuck::Zeroable>::zeroed();
                    link_map.l_next = next;
                    link_map
                })
                .ok_or_else(|| crate::Error::ModuleState {
                    operation: "read link map",
                    detail: "missing mock value".to_string(),
                })
        } else {
            Err(crate::Error::ModuleState {
                operation: "read link-map next",
                detail: "injected read failure".to_string(),
            })
        }
    }

    fn read_link_map_image(&self, _link_map: &LinkMap) -> Result<LinkMapImage> {
        Ok(LinkMapImage {
            load_bias: 0,
            name: SmallVec::new(),
        })
    }

    fn link_map_tail(&self) -> Result<u64> {
        self.tail.ok_or_else(|| crate::Error::ModuleState {
            operation: "walk link map",
            detail: "injected read failure".to_string(),
        })
    }
}

struct UnreadableConsistencyReader;

impl LinkMapReader for UnreadableConsistencyReader {
    fn is_consistent(&self) -> Result<bool> {
        Err(crate::Error::ModuleState {
            operation: "read linker state",
            detail: "injected read failure".to_string(),
        })
    }

    fn read_link_map(&self, _addr: u64) -> Result<LinkMap> {
        unreachable!()
    }

    fn read_link_map_image(&self, _link_map: &LinkMap) -> Result<LinkMapImage> {
        unreachable!()
    }

    fn link_map_tail(&self) -> Result<u64> {
        unreachable!()
    }
}

/// The first check requests a refresh; adopting its snapshot sets the baseline.
fn seed_link_map_baseline(mgr: &mut ModuleManager, reader: &MockLinkMapReader) {
    assert!(mgr.check_for_changes_with(reader));
    mgr.update_link_map_tail_with();
}

#[test]
fn test_check_for_changes_ignores_transient_consistency_read_error() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(123), None);

    assert!(!mgr.check_for_changes_with(&UnreadableConsistencyReader));
}

#[test]
fn test_check_for_changes_reanchors_after_old_tail_read_error() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(123), None);

    let seed_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    seed_link_map_baseline(&mut mgr, &seed_reader);

    let unreadable_tail_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x2000),
        next_for_tail: Some(0),
        next_read_succeeds: false,
    };
    assert!(mgr.check_for_changes_with(&unreadable_tail_reader));

    mgr.update_link_map_tail_with();
    assert_eq!(mgr.last_link_map_tail, 0x2000);
    assert!(!mgr.refresh_pending);
}

#[test]
fn test_check_for_changes_ignores_transient_old_tail_read_error() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(123), None);
    let seed_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    seed_link_map_baseline(&mut mgr, &seed_reader);

    let unreadable_tail_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: false,
    };
    assert!(!mgr.check_for_changes_with(&unreadable_tail_reader));
}

#[test]
fn test_check_for_changes_retries_refresh_for_fully_unreadable_chain() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(123), None);
    let seed_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    seed_link_map_baseline(&mut mgr, &seed_reader);

    let unreadable_chain_reader = MockLinkMapReader {
        consistent: true,
        tail: None,
        next_for_tail: Some(0),
        next_read_succeeds: false,
    };
    assert!(mgr.check_for_changes_with(&unreadable_chain_reader));

    mgr.update_link_map_tail_with();

    let reseed_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x2000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    assert!(!mgr.check_for_changes_with(&reseed_reader));
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    assert!(mgr.check_for_changes_with(&reseed_reader));
    mgr.update_link_map_tail_with();
    mgr.last_maps_refresh = Instant::now();
    assert!(!mgr.check_for_changes_with(&reseed_reader));
}

#[test]
fn test_check_for_changes_detects_append_when_old_tail_has_next() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(123), None);
    let seed_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    seed_link_map_baseline(&mut mgr, &seed_reader);

    let append_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x3000),
        next_for_tail: Some(0x2000),
        next_read_succeeds: true,
    };
    assert!(mgr.check_for_changes_with(&append_reader));
}

#[test]
fn test_link_map_baseline_is_read_before_the_maps_refresh() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(123), None);
    let before_load = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    assert!(mgr.check_for_changes_with(&before_load));

    // A dlopen appends 0x2000 after refresh() has read the maps.
    let after_load = MockLinkMapReader {
        tail: Some(0x2000),
        next_for_tail: Some(0x2000),
        ..before_load
    };
    mgr.update_link_map_tail_with();
    assert_eq!(mgr.last_link_map_tail, 0x1000);
    assert!(mgr.check_for_changes_with(&after_load));

    // Another load after the next maps read must also remain detectable.
    let after_second_load = MockLinkMapReader {
        tail: Some(0x3000),
        next_for_tail: Some(0x3000),
        ..after_load
    };
    mgr.update_link_map_tail_with();
    assert_eq!(mgr.last_link_map_tail, 0x2000);
    assert!(mgr.check_for_changes_with(&after_second_load));
}

#[test]
fn test_check_for_changes_retries_until_successful_refresh_reanchors_tail() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(123), None);
    let seed_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    seed_link_map_baseline(&mut mgr, &seed_reader);

    let append_with_unreadable_tail_reader = MockLinkMapReader {
        consistent: true,
        tail: None,
        next_for_tail: Some(0x2000),
        next_read_succeeds: true,
    };
    assert!(mgr.check_for_changes_with(&append_with_unreadable_tail_reader));
    mgr.update_link_map_tail_with();

    let stabilized_reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x3000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    assert!(!mgr.check_for_changes_with(&stabilized_reader));
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    assert!(mgr.check_for_changes_with(&stabilized_reader));

    mgr.update_link_map_tail_with();
    mgr.last_maps_refresh = Instant::now();
    assert!(!mgr.check_for_changes_with(&stabilized_reader));
}

#[test]
fn periodic_maps_refresh_detects_replacement_despite_an_unchanged_link_map_tail() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    struct Fixture(Child);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    // Keep mappings independent of concurrent symbolization tests in this process.
    let mut fixture = Fixture(
        Command::new("sh")
            .args(["-c", "printf 'ready\\n'; read finish"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut ready = String::new();
    BufReader::new(fixture.0.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    let mut mgr = ModuleManager::new(
        LinuxProcess::without_liveness_check(fixture.0.id() as i32),
        None,
    );
    let reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    seed_link_map_baseline(&mut mgr, &reader);

    // Represent the previously loaded image; the real maps no longer contain it.
    let old =
        ModuleManager::parse_maps_line("1000-2000 r-xp 00000000 08:01 12345 /removed-library.so")
            .unwrap();
    mgr.replace_modules(SortedModules::new(vec![old]).unwrap());
    mgr.framehop_attempted_paths
        .insert(PathBuf::from("/removed-library.so"));
    mgr.attempted_mappings.recent.push(0x1000..0x2000);
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;

    assert!(mgr.check_for_changes_with(&reader));
    let stale = mgr.refresh().unwrap();
    assert_eq!(mgr.last_link_map_tail, 0);
    mgr.update_link_map_tail_with();
    assert_eq!(mgr.last_link_map_tail, 0x1000);
    assert!(stale.contains(Path::new("/removed-library.so")));
    assert!(!mgr
        .framehop_attempted_paths
        .contains(Path::new("/removed-library.so")));
    assert!(mgr.attempted_mappings.recent.is_empty());
    assert_eq!(mgr.generation(), 1);
    assert!(!mgr.check_for_changes_with(&reader));
    let accepted_fingerprint = mgr.last_maps_fingerprint;
    assert!(accepted_fingerprint.is_some());

    // A later reconciliation of the same layout must not invalidate consumers.
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    assert!(mgr.check_for_changes_with(&reader));
    assert!(mgr.refresh().unwrap().is_empty());
    mgr.update_link_map_tail_with();
    assert_eq!(mgr.last_link_map_tail, 0x1000);
    assert!(mgr.pending_link_map.is_none());
    assert_eq!(mgr.generation(), 1);
    assert_eq!(mgr.last_maps_fingerprint, accepted_fingerprint);

    // A failed baseline update still needs a retry after unchanged maps succeed.
    mgr.last_link_map_tail = 0;
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    let unreadable_tail = MockLinkMapReader {
        tail: None,
        ..reader
    };
    assert!(mgr.check_for_changes_with(&unreadable_tail));
    assert!(mgr.refresh().unwrap().is_empty());
    mgr.update_link_map_tail_with();
    assert!(mgr.refresh_pending);
    let recovered_tail = MockLinkMapReader {
        tail: Some(0x2000),
        ..unreadable_tail
    };
    assert!(!mgr.check_for_changes_with(&recovered_tail));
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    assert!(mgr.check_for_changes_with(&recovered_tail));
    mgr.refresh().unwrap();
    mgr.update_link_map_tail_with();
    assert_eq!(mgr.last_link_map_tail, 0x2000);
    assert!(!mgr.refresh_pending);
    mgr.reset_after_exec();
    assert!(mgr.last_maps_fingerprint.is_none());
}

#[test]
fn periodic_maps_refresh_without_linker_reader_throttles_failed_attempts() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(-1), None);
    assert!(!mgr.check_for_changes::<LinuxProcess>(None));
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    assert!(mgr.check_for_changes::<LinuxProcess>(None));
    assert!(mgr.refresh().is_err());
    assert!(!mgr.check_for_changes::<LinuxProcess>(None));
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    assert!(mgr.check_for_changes::<LinuxProcess>(None));
}

#[test]
fn pending_linker_signal_cannot_bypass_failed_maps_attempt_backoff() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(-1), None);
    let reader = MockLinkMapReader {
        consistent: true,
        tail: Some(0x1000),
        next_for_tail: Some(0x2000),
        next_read_succeeds: true,
    };
    seed_link_map_baseline(&mut mgr, &reader);
    assert!(mgr.check_for_changes_with(&reader));
    assert!(mgr.refresh().is_err());
    assert!(mgr.refresh_pending);
    assert!(!mgr.check_for_changes_with(&reader));
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    assert!(mgr.check_for_changes_with(&reader));
}

#[test]
fn overdue_maps_refresh_waits_for_a_consistent_linker() {
    let mut mgr = ModuleManager::new(LinuxProcess::without_liveness_check(-1), None);
    mgr.last_maps_refresh = Instant::now() - MAPS_REVALIDATION_INTERVAL;
    let mut reader = MockLinkMapReader {
        consistent: false,
        tail: Some(0x1000),
        next_for_tail: Some(0),
        next_read_succeeds: true,
    };
    assert!(!mgr.check_for_changes_with(&reader));
    assert!(!mgr.check_for_changes_with(&UnreadableConsistencyReader));
    reader.consistent = true;
    assert!(mgr.check_for_changes_with(&reader));
}

#[test]
fn replaced_mapping_invalidates_its_path() {
    let old = ModuleManager::parse_maps("1000-2000 r-xp 0 08:01 42 /tmp/libjit.so").unwrap();
    assert!(ModuleManager::compute_stale_paths(&old, &old).is_empty());
    for maps in [
        "1000-2000 r-xp 0 08:01 43 /tmp/libjit.so",
        "1000-2000 r-xp 0 08:02 42 /tmp/libjit.so",
    ] {
        let new = ModuleManager::parse_maps(maps).unwrap();
        assert_eq!(
            ModuleManager::compute_stale_paths(&old, &new),
            HashSet::from_iter([PathBuf::from("/tmp/libjit.so")])
        );
        assert_eq!(
            stackpulse_jit::Mapping::file_identity(&new[0]),
            new[0].file_identity
        );
    }
}
